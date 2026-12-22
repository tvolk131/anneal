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
                ("services", "Runtime service labels for uncached tests. Build and install actions stay independent."),
                ("test_network", "Set to loopback when tests open localhost ports. Linux keeps them isolated and cached. macOS runs them uncached, and they can reach other services on the machine."),
                ("src", "Use a pinned repository, http_archive, or source tree transformation in place of the local package."),
                ("subdir", "Select a directory relative to src, for example services/api."),
                ("test_toolchains", "Additional toolchains available when running Cargo tests."),
                ("exclude", "Package-relative files or directory trees omitted from the Cargo source snapshot. Keep every build and test input."),
                ("doctests", "Default True. Disable only for configurations whose library examples require other features. Keep a target that runs them."),
                ("exclude_integration_tests", "Explicit package:test or package:* exclusions for integration tests. Document how CI runs omitted suites."),
                ("rustfmt", "Default False. Include a workspace formatting check using the rustfmt toolchain."),
                ("clippy", "Default False. Include cargo clippy across workspace targets."),
                ("clippy_args", "Lint arguments after -- such as [-D, warnings]. Requires clippy = True."),
                ("warm_tests", "Default False. In incremental mode, seeds Linux tests or reuses macOS vendor."),
                ("incremental_tests", "Default False. Enables CARGO_INCREMENTAL=1 for selected debug [test:...] runs."),
                ("data", "Default empty. Upstream targets staged into Cargo actions (list or {label: dest})."),
                ("git_sources", "Default empty. Maps Cargo.lock git+...#<commit> keys to {url, sha256} pins."),
                ("proc_macro_inputs", "Default unset. Staged paths for all proc-macros; excl. vendor_proc_macro_inputs."),
                ("vendor_proc_macro_inputs", "Default unset. Staged paths for vendored proc-macros; excl. proc_macro_inputs."),
                ("reuse_test_dependencies", "Default false. Reuse eligible workspace compiler outputs locally and private registry builds on clone-capable filesystems for incremental test edits. Requires vendor_proc_macro_inputs covering registry build script reads too."),
                ("native_libs", "Default []. Native-lib toolchain keys mounted on compile and unit test-run."),
                ("features", "Default []. Cargo --features names; cannot combine with all_features = True."),
                ("all_features", "Default False. Passes --all-features; cannot combine with features/no_default_features."),
                ("no_default_features", "Default False. Passes --no-default-features to Cargo."),
                ("env", "Default {}. Extra string env vars for Cargo; rejects RUSTFLAGS and reserved keys."),
            ],
        },
        "service" => Notes {
            summary: "Start a process inside each consuming test sandbox, wait for readiness and supervise shutdown.",
            outputs: "A service provider for the services list on tests and dependent services.",
            toolchains: "Python supervisor, plus the declared runtime tools.",
            example: r#"cargo_workspace(name = "app")

service(
    name = "api",
    executable = "//:app[bin:api]",
    readiness = {"kind": "unix_socket"},
)

command_test(name = "api_test", services = ["//:api"], cmd = "test -S $ANNEAL_SERVICE_API_SOCK")
"#,
            attrs: &[
                ("executable", "Executable label such as //:app[bin:api]. Specify one of executable, cmd or preset."),
                ("cmd", "Shell command for the foreground service process."),
                ("args", "Arguments to the service executable."),
                ("srcs", "Local files to stage for the service."),
                ("deps", "Additional artifact labels or a label-to-destination map."),
                ("services", "Prerequisite services started before this one."),
                ("toolchains", "Named runtime tools available to the service."),
                ("env", "Environment variables for the service process."),
                ("export_env", "Environment variables exposed to consumers."),
                ("readiness", "Probe kind and options. Supports unix_socket, file, command, tcp, http and none."),
                ("network", "unix or isolated loopback. Unsupported isolation fails closed."),
                ("workdir", "Relative working directory in the service tree."),
                ("startup_timeout_ms", "Time allowed to reach readiness in milliseconds."),
                ("shutdown_timeout_ms", "Time allowed for graceful shutdown in milliseconds."),
                ("health_interval_ms", "Interval between health checks in milliseconds."),
                ("init_sql", "Ordered package-relative PostgreSQL fixture files applied after readiness."),
                ("init_cmd", "Run this initialization command before allowing dependent services or tests to start."),
                ("preset", "Use a postgres or redis service with a matching toolchain."),
            ],
        },
        "browser_test" => Notes {
            summary: "Run an uncached browser test against private Linux loopback services.",
            outputs: "Test results and service failure logs.",
            toolchains: "Pinned playwright by default, Python supervisor and posix-runtime.",
            example: r#"service(
    name = "web",
    cmd = "python3 -I -m http.server 8123 --bind 127.0.0.1",
    srcs = ["index.html"],
    toolchains = ["python"],
    network = "loopback",
    readiness = {"kind": "http", "port": 8123},
)

browser_test(name = "ui", services = ["//:web"], srcs = ["ui.cjs"], cmd = "node ui.cjs")
"#,
            attrs: &[
                ("services", "Required nonempty list of service labels."),
                ("timeout_ms", "Bound startup and test execution in milliseconds."),
                ("srcs", "Package-relative input files for the browser client."),
                ("deps", "Artifact labels or a map from label to destination."),
                ("toolchains", "Pinned browser runtime and any additional tools."),
                ("env", "Additional test environment. Pinned browser settings are reserved."),
                ("cmd", "Command run after services are ready."),
            ],
        },
        "command_test" => Notes {
            summary: "Sealed shell test action executed by anneal test.",
            outputs: "Test action (results.txt). Reports case counts for libtest, TAP, node --test, Python unittest and pytest summaries. Other commands use exit status.",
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
                ("timeout_ms", "Time limit for the test command in milliseconds."),
                ("services", "Service labels started and stopped inside this test. Service tests run uncached."),
                ("test_network", "Set to loopback when tests open localhost ports. Linux keeps them isolated and cached. macOS runs them uncached, and they can reach other services on the machine."),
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
        "github_repository" => Notes {
            summary: "Fetch the archive for a pinned commit and verify its bytes.",
            outputs: "One extracted source tree, usable by workspace src or a tree transformation.",
            toolchains: "posix-runtime for tar. Zip extraction runs in-process.",
            example: r#"github_repository(
    name = "upstream",
    repo = "BurntSushi/aho-corasick",
    rev = "56256dca1bcd2365fd1dc987c1c06195429a2e2c",
    sha256 = "b63614acd239e11a4524b3ac5520ef0a3778c382540470b74a5e8364a969f9fe",
)
"#,
            attrs: &[
                ("repo", "GitHub owner/repository."),
                ("rev", "Full 40-hex commit ID."),
                ("sha256", "64-hex SHA-256 archive digest. Supply exactly one digest."),
                ("sha512", "Alternative sha512-<base64> archive integrity pin."),
                ("archive_url", "Mirror URL with the full commit ID in the path."),
                ("out_dir", "Output tree path. Defaults to the target name."),
                ("strip_prefix", "Directory to strip during extraction."),
                ("archive_type", "Choose tar or zip."),
            ],
        },
        "git_repository" => Notes {
            summary: "Fetch the archive for a pinned commit and verify its bytes.",
            outputs: "One extracted source tree, usable by workspace src or a tree transformation.",
            toolchains: "posix-runtime for tar. Zip extraction runs in-process.",
            example: r#"git_repository(
    name = "upstream",
    remote = "https://github.com/BurntSushi/aho-corasick.git",
    rev = "56256dca1bcd2365fd1dc987c1c06195429a2e2c",
    sha256 = "b63614acd239e11a4524b3ac5520ef0a3778c382540470b74a5e8364a969f9fe",
)
"#,
            attrs: &[
                ("remote", "HTTP(S) Git remote. Supply archive_url for non-GitHub remotes."),
                ("rev", "Full 40-hex commit ID."),
                ("sha256", "64-hex SHA-256 archive digest. Supply exactly one digest."),
                ("sha512", "Alternative sha512-<base64> archive integrity pin."),
                ("archive_url", "Mirror URL with the full commit ID in the path."),
                ("out_dir", "Output tree path. Defaults to the target name."),
                ("strip_prefix", "Directory to strip during extraction."),
                ("archive_type", "Choose tar or zip."),
            ],
        },
        "patch_tree" => Notes {
            summary: "Apply these local unified diffs in order to a private copy.",
            outputs: "One immutable source tree. Use it as src in another rule.",
            toolchains: "python and git.",
            example: r#"github_repository(
    name = "upstream",
    repo = "BurntSushi/aho-corasick",
    rev = "56256dca1bcd2365fd1dc987c1c06195429a2e2c",
    sha256 = "b63614acd239e11a4524b3ac5520ef0a3778c382540470b74a5e8364a969f9fe",
)

patch_tree(name = "source", src = "//:upstream", patches = ["fix.patch"])
"#,
            attrs: &[
                ("src", "Label exposing one input tree."),
                ("patches", "Apply these local unified diffs in order to a private copy."),
                ("out_dir", "Output tree path. Defaults to the target name."),
            ],
        },
        "overlay_tree" => Notes {
            summary: "Map destination paths in the new tree to local source files.",
            outputs: "One immutable source tree. Use it as src in another rule.",
            toolchains: "python.",
            example: r#"github_repository(
    name = "upstream",
    repo = "BurntSushi/aho-corasick",
    rev = "56256dca1bcd2365fd1dc987c1c06195429a2e2c",
    sha256 = "b63614acd239e11a4524b3ac5520ef0a3778c382540470b74a5e8364a969f9fe",
)

overlay_tree(name = "source", src = "//:upstream", files = {"Cargo.lock": "search.lock"})
"#,
            attrs: &[
                ("src", "Label exposing one input tree."),
                ("files", "Map destination paths in the new tree to local source files."),
                ("out_dir", "Output tree path. Defaults to the target name."),
            ],
        },
        "subtree" => Notes {
            summary: "Select this clean directory relative to the source tree.",
            outputs: "One immutable source tree. Use it as src in another rule.",
            toolchains: "python.",
            example: r#"github_repository(
    name = "upstream",
    repo = "BurntSushi/aho-corasick",
    rev = "56256dca1bcd2365fd1dc987c1c06195429a2e2c",
    sha256 = "b63614acd239e11a4524b3ac5520ef0a3778c382540470b74a5e8364a969f9fe",
)

subtree(name = "source", src = "//:upstream", subdir = "services/api")
"#,
            attrs: &[
                ("src", "Label exposing one input tree."),
                ("subdir", "Select this clean directory relative to the source tree."),
                ("out_dir", "Output tree path. Defaults to the target name."),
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
        "npm_workspace" => Notes {
            summary: "Single-package npm ci with a v2 or v3 package-lock.json and SHA-512 pinned registry tarballs. Scripts are explicit and run offline.",
            outputs: "Exposes the [env] installation tree and [<script>] groups. Typecheck aliases [check]. Test scripts register test actions.",
            toolchains: "node (npm, node), posix-runtime.",
            example: r#"nickel_eval(name = "cfg", src = "config.ncl", out = "config.json")

npm_workspace(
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
                ("env", "Environment shared by scripts. Each script can supply its own env map."),
                ("services", "Runtime service labels for uncached tests. Build and install actions stay independent."),
                ("test_network", "Set to loopback when tests open localhost ports. Linux keeps them isolated and cached. macOS runs them uncached, and they can reach other services on the machine."),
                ("src", "Use a pinned repository, http_archive, or source tree transformation in place of the local package."),
                ("subdir", "Select a directory relative to src, for example services/api."),
                ("node_modules", "Reuse another npm_workspace installation tree, e.g. //tools:js[env]. Use the same dependency set."),
                ("srcs", "Explicit package-relative files for all scripts. Omit for whole-package discovery or use per-script inputs. Manifests and routed data remain available."),
                ("scripts", "Maps scripts to kind, outputs, output_dirs, deterministic, env and optional inputs. Do not combine inputs with srcs. Test scripts may opt out with services = False. Check/typecheck may omit outputs."),
                ("data", "Default empty. Upstream targets routed into scripts (list or {label: dest})."),
            ],
        },
        "pnpm_workspace" => Notes {
            summary: "Offline pnpm workspace install plus declared build and test scripts.",
            outputs: "Exposes the [env] installation tree and [<script>] groups. Typecheck aliases [check]. Test scripts register test actions.",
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
                ("skip_dependency_builds", "Acknowledge approved packages that work without lifecycle builds. Installs always use --ignore-scripts. Use * to acknowledge all packages."),
                ("env", "Environment shared by scripts. Each script can supply its own env map."),
                ("services", "Runtime service labels for uncached tests. Build and install actions stay independent."),
                ("test_network", "Set to loopback when tests open localhost ports. Linux keeps them isolated and cached. macOS runs them uncached, and they can reach other services on the machine."),
                ("src", "Use a pinned repository, http_archive, or source tree transformation in place of the local package."),
                ("subdir", "Select a directory relative to src, for example services/api."),
                ("scripts", "Default {} (install only). Maps scripts to kind, outputs, output_dirs, deterministic and env. Test scripts may opt out with services = False. Check/typecheck may omit outputs."),
                ("data", "Default empty. Upstream targets routed into scripts (list or {label: dest})."),
            ],
        },
        "python_workspace" => Notes {
            summary: "Syncs a locked Python environment from local or hash-pinned registry wheels. Checks sources, runs tests and generates files or builds a wheel.",
            outputs: "Exposes [check] and the reusable [env] tree. A generator or wheel supplies the default files and [generate] or [wheel]. A test registers a test action.",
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
                ("services", "Service labels started in the test sandbox. Requires test."),
                ("test_network", "Set to loopback when tests open localhost ports. Linux keeps them isolated and cached. macOS runs them uncached, and they can reach other services on the machine."),
                ("src", "Use a pinned repository, http_archive, or source tree transformation in place of the local package."),
                ("subdir", "Select a directory relative to src, for example services/api."),
                ("srcs", "Package-relative source files (pyproject.toml and uv.lock are implicit)."),
                ("deps", "Default empty. Upstream targets staged into sandbox (list or {label: dest})."),
                ("venv", "Reuse a python_workspace environment by label, e.g. //tools:python[env]. The supplying target owns pyproject.toml and uv.lock."),
                ("test", "Default omitted (no test action). Non-empty Python argv (always non-cacheable)."),
                ("writable_test_srcs", "Regular files from srcs to copy privately for test-only mutations. Requires test. Other phases keep immutable inputs."),
                ("wheel", "Bare .whl filename built into dist/<wheel>. Mutually exclusive with generate."),
                ("generate", "Python arguments for a generator run in the locked environment. Declare outs or out_dirs."),
                ("outs", "Package-relative files written by generate."),
                ("out_dirs", "Package-relative directory trees written by generate."),
                ("env", "Variables for generate and test. Anneal adds src/ and the package root to PYTHONPATH. UV_*, PATH, VIRTUAL_ENV and Python isolation variables including PYTHONPATH are reserved. Keep secrets out of BUILD files."),
                ("deterministic", "Default False. Enable only for reproducible generator or wheel outputs. Tests always run."),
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
