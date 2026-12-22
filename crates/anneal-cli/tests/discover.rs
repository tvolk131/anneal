//! End-to-end CLI regression tests for read-only phase 4 discovery commands:
//! `describe`, `owners`, `deps`, `rdeps`, and `tests-for`.

mod common;
use common::{offline_anneal as anneal, strings};

use common::write_file;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

fn ok(root: &Path, args: &[&str]) -> String {
    common::success(anneal(root, args), args)
}

fn ok_json(root: &Path, args: &[&str]) -> Value {
    common::success_report(&ok(root, args))
}

fn err_json(root: &Path, args: &[&str]) -> Value {
    let out = anneal(root, args);
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit 2 for {args:?}, got {:?}:\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let raw = String::from_utf8(out.stdout).unwrap();
    let val: Value =
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid error JSON ({e}):\n{raw}"));
    assert_eq!(val["version"], 1, "{val}");
    assert_eq!(val["ok"], false, "{val}");
    val
}

fn polyglot_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/polyglot")
        .canonicalize()
        .expect("examples/polyglot exists")
}

#[test]
fn describe_reports_targets_kinds_supports_deps_commands_routes_and_aliases() {
    let tmp = common::workspace(&[
        (
            "src/BUILD",
            "filegroup(name = \"raw\", srcs = [\"a.txt\"])\n",
        ),
        (
            "gen/BUILD",
            "genrule(name = \"schema\", outs = [\"schema.json\"], cmd = \"true\")\n",
        ),
        (
            "app/BUILD",
            r#"
cargo_workspace(
    name = "api",
    data = {
        "//gen:schema": "generated/schema.json",
        "//src:raw": "fixtures/a.txt",
    },
)
alias(name = "api_alias", actual = "//app:api")
command_test(name = "smoke", deps = ["//app:api"], cmd = "true")
"#,
        ),
    ]);
    let root = tmp.path();

    let all = ok_json(root, &["describe", "--json"]);
    assert_eq!(all["command"], "describe");
    assert_eq!(
        strings(&all["targets"]),
        vec![
            "//app:api",
            "//app:api_alias",
            "//app:smoke",
            "//gen:schema",
            "//src:raw",
        ]
    );

    let one = ok_json(root, &["describe", "//app:api", "--json"]);
    assert_eq!(strings(&one["targets"]), vec!["//app:api"]);
    let api = &one["descriptions"][0];
    assert_eq!(api["target"], "//app:api");
    assert_eq!(api["package"], "//app");
    assert_eq!(api["build_file"], "app/BUILD");
    assert_eq!(api["kind"], "cargo_workspace");
    assert_eq!(strings(&api["supports"]), vec!["check", "test", "build"]);
    assert_eq!(strings(&api["deps"]), vec!["//gen:schema", "//src:raw"]);
    assert_eq!(
        api["commands"],
        serde_json::json!([
            {"kind": "check", "command": "anneal check //app:api", "argv": ["anneal", "check", "//app:api"]},
            {"kind": "test", "command": "anneal test //app:api", "argv": ["anneal", "test", "//app:api"]},
            {"kind": "build", "command": "anneal build //app:api", "argv": ["anneal", "build", "//app:api"]},
        ])
    );

    // Only the generating `genrule` route is reported as a generated input; source-only `filegroup` is omitted.
    let routes = api["generated_inputs"].as_array().unwrap();
    assert_eq!(routes.len(), 1, "{routes:?}");
    assert_eq!(routes[0]["path"], "app/generated/schema.json");
    assert_eq!(routes[0]["destination"], "generated/schema.json");
    assert_eq!(routes[0]["attr"], "data");
    assert_eq!(routes[0]["consumer"], "//app:api");
    assert_eq!(routes[0]["source"], "//gen:schema");
    assert_eq!(routes[0]["producer"], "//gen:schema");
    assert_eq!(routes[0]["producer_kind"], "genrule");

    let alias_report = ok_json(root, &["describe", "//app:api_alias", "--json"]);
    let alias_desc = &alias_report["descriptions"][0];
    assert_eq!(alias_desc["kind"], "alias");
    assert_eq!(alias_desc["alias_actual"], "//app:api");
    assert_eq!(alias_desc["resolved_target"], "//app:api");
    assert_eq!(
        strings(&alias_desc["supports"]),
        vec!["check", "test", "build"]
    );

    let pattern = ok_json(root, &["describe", "//app:all", "--json"]);
    assert_eq!(
        strings(&pattern["targets"]),
        vec!["//app:api", "//app:api_alias", "//app:smoke"]
    );

    let human = ok(root, &["describe", "//app:api"]);
    assert!(human.contains("//app:api [cargo_workspace]"), "{human}");
    assert!(human.contains("supports: check, test, build"), "{human}");
    assert!(
        human.contains("app/generated/schema.json <- //gen:schema"),
        "{human}"
    );
    assert!(human.contains("anneal test //app:api"), "{human}");

    let missing = err_json(root, &["describe", "//app:missing", "--json"]);
    assert!(
        missing["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown target //app:missing"),
        "{missing}"
    );
    assert!(!root.join(".anneal").exists());
}

#[test]
fn deps_and_rdeps_are_direct_only_with_canonical_labels() {
    let tmp = common::workspace(&[
        ("base/BUILD", "genrule(name = \"base\", outs = [\"b.txt\"], cmd = \"true\")\n"),
        (
            "mid/BUILD",
            "cargo_workspace(name = \"mid\", data = {\"//base:base\": \"gen/b.txt\"})\n",
        ),
        (
            "top/BUILD",
            "genrule(name = \"top\", deps = [\"//mid:mid[bin:tool]\"], outs = [\"t.txt\"], cmd = \"true\")\n",
        ),
        ("other/BUILD", "genrule(name = \"other\", outs = [\"o.txt\"], cmd = \"true\")\n"),
    ]);
    let root = tmp.path();

    let top_deps = ok_json(root, &["deps", "//top:top", "--json"]);
    assert_eq!(top_deps["command"], "deps");
    assert_eq!(top_deps["target"], "//top:top");
    assert_eq!(strings(&top_deps["targets"]), vec!["//mid:mid"]);
    assert_eq!(top_deps["deps"][0]["target"], "//mid:mid");
    assert_eq!(top_deps["deps"][0]["declared"], "//mid:mid[bin:tool]");
    assert_eq!(top_deps["deps"][0]["kind"], "cargo_workspace");

    let base_deps = ok_json(root, &["deps", "//base:base", "--json"]);
    assert!(strings(&base_deps["targets"]).is_empty());
    let base_deps_human = ok(root, &["deps", "//base:base"]);
    assert!(base_deps_human.contains("none"), "{base_deps_human}");

    let base_rdeps = ok_json(root, &["rdeps", "//base:base", "--json"]);
    assert_eq!(base_rdeps["command"], "rdeps");
    assert_eq!(base_rdeps["target"], "//base:base");
    assert_eq!(strings(&base_rdeps["targets"]), vec!["//mid:mid"]);
    assert_eq!(base_rdeps["generated_inputs"][0]["path"], "mid/gen/b.txt");
    assert_eq!(base_rdeps["generated_inputs"][0]["consumer"], "//mid:mid");

    let mid_rdeps = ok_json(root, &["rdeps", "//mid:mid", "--json"]);
    assert_eq!(strings(&mid_rdeps["targets"]), vec!["//top:top"]);
    assert_eq!(mid_rdeps["rdeps"][0]["declared"], "//mid:mid[bin:tool]");

    let top_rdeps = ok_json(root, &["rdeps", "//top:top", "--json"]);
    assert!(strings(&top_rdeps["targets"]).is_empty());

    let missing_deps = err_json(root, &["deps", "//missing:t", "--json"]);
    assert!(
        missing_deps["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown target //missing:t"),
        "{missing_deps}"
    );
    let missing_rdeps = err_json(root, &["rdeps", "//missing:t", "--json"]);
    assert!(
        missing_rdeps["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown target //missing:t"),
        "{missing_rdeps}"
    );
    assert!(!root.join(".anneal").exists());
}

#[test]
fn owners_is_package_level_including_nested_root_unowned_and_generated_routes() {
    let tmp = common::workspace(&[
        (
            "pkg/BUILD",
            r#"
genrule(name = "gen", outs = ["g.json"], cmd = "true")
command_test(name = "check", deps = ["//pkg:gen"], cmd = "true")
"#,
        ),
        (
            "pkg/sub/BUILD",
            "filegroup(name = \"sub\", srcs = [\"a.txt\"])\n",
        ),
        (
            "app/BUILD",
            "cargo_workspace(name = \"app\", data = {\"//pkg:gen\": \"generated/g.json\"})\n",
        ),
    ]);
    let root = tmp.path();

    let pkg_owner = ok_json(root, &["owners", "pkg/src/lib.rs", "--json"]);
    assert_eq!(pkg_owner["command"], "owners");
    assert_eq!(pkg_owner["granularity"], "package");
    assert_eq!(pkg_owner["owned"], true);
    assert_eq!(pkg_owner["package"], "//pkg");
    assert_eq!(pkg_owner["build_file"], "pkg/BUILD");
    assert_eq!(
        strings(&pkg_owner["targets"]),
        vec!["//pkg:check", "//pkg:gen"]
    );
    assert!(pkg_owner["generated_inputs"].as_array().unwrap().is_empty());

    // Nested package shadows enclosing parent package.
    let nested = ok_json(root, &["owners", "pkg/sub/deep/file.txt", "--json"]);
    assert_eq!(nested["package"], "//pkg/sub");
    assert_eq!(strings(&nested["targets"]), vec!["//pkg/sub:sub"]);

    // Unmaterialized generated input route still reports package ownership and producer target.
    let generated = ok_json(root, &["owners", "./app/generated/g.json", "--json"]);
    assert_eq!(generated["path"], "app/generated/g.json");
    assert_eq!(generated["owned"], true);
    assert_eq!(generated["package"], "//app");
    assert_eq!(strings(&generated["targets"]), vec!["//app:app"]);
    let routes = generated["generated_inputs"].as_array().unwrap();
    assert_eq!(routes.len(), 1, "{routes:?}");
    assert_eq!(routes[0]["producer"], "//pkg:gen");
    assert_eq!(routes[0]["producer_kind"], "genrule");
    assert_eq!(routes[0]["consumer"], "//app:app");
    assert_eq!(routes[0]["attr"], "data");

    // Unowned file when no root BUILD exists.
    let unowned = ok_json(root, &["owners", "flake.nix", "--json"]);
    assert_eq!(unowned["owned"], false);
    assert!(unowned["package"].is_null());
    assert!(strings(&unowned["targets"]).is_empty());
    assert!(
        unowned["note"].as_str().unwrap().contains("workspace-wide"),
        "{unowned}"
    );
    let unowned_human = ok(root, &["owners", "flake.nix"]);
    assert!(unowned_human.contains("package-level"), "{unowned_human}");
    assert!(unowned_human.contains("unowned"), "{unowned_human}");

    let escaped = err_json(root, &["owners", "../outside.txt", "--json"]);
    assert!(
        escaped["error"]["message"]
            .as_str()
            .unwrap()
            .contains("escapes workspace root"),
        "{escaped}"
    );
    assert!(!root.join(".anneal").exists());

    // Root BUILD makes top-level files owned by `//`.
    let root_ws = tempfile::tempdir().unwrap();
    write_file(
        root_ws.path(),
        "BUILD",
        "command_test(name = \"root_t\", cmd = \"true\")\n",
    );
    let root_owned = ok_json(root_ws.path(), &["owners", "README.md", "--json"]);
    assert_eq!(root_owned["owned"], true);
    assert_eq!(root_owned["package"], "//");
    assert_eq!(root_owned["build_file"], "BUILD");
    assert_eq!(strings(&root_owned["targets"]), vec!["//:root_t"]);
    assert!(!root_ws.path().join(".anneal").exists());
}

#[test]
fn tests_for_returns_conservative_downstream_tests_and_unowned_fallback() {
    let tmp = common::workspace(&[
        (
            "proto/BUILD",
            "genrule(name = \"gen\", outs = [\"api.rs\"], cmd = \"true\")\n",
        ),
        (
            "api/BUILD",
            r#"
cargo_workspace(name = "api", data = {"//proto:gen": "src/gen.rs"})
alias(name = "api_alias", actual = "//api:api")
"#,
        ),
        (
            "smoke/BUILD",
            "command_test(name = \"smoke\", deps = [\"//api:api\"], cmd = \"true\")\n",
        ),
        (
            "isolated/BUILD",
            "genrule(name = \"iso\", outs = [\"x\"], cmd = \"true\")\n",
        ),
        (
            "other/BUILD",
            "command_test(name = \"other_test\", cmd = \"true\")\n",
        ),
    ]);
    let root = tmp.path();

    let proto = ok_json(root, &["tests-for", "proto/schema.proto", "--json"]);
    assert_eq!(proto["command"], "tests-for");
    assert_eq!(proto["owned"], true);
    assert_eq!(proto["package"], "//proto");
    assert_eq!(proto["workspace_wide"], false);
    assert_eq!(
        strings(&proto["targets"]),
        vec!["//api:api", "//smoke:smoke"]
    );
    let tests = proto["tests"].as_array().unwrap();
    assert_eq!(tests.len(), 2, "{tests:?}");
    assert_eq!(tests[0]["target"], "//api:api");
    assert_eq!(tests[0]["scope"], "dependency");
    assert_eq!(strings(&tests[0]["path"]), vec!["//api:api", "//proto:gen"]);
    assert_eq!(
        strings(&tests[0]["argv"]),
        vec!["anneal", "test", "//api:api"]
    );
    assert!(tests[0]["reason"].as_str().unwrap().contains("//proto:gen"));

    assert_eq!(tests[1]["target"], "//smoke:smoke");
    assert_eq!(tests[1]["scope"], "dependency");
    assert_eq!(
        strings(&tests[1]["path"]),
        vec!["//smoke:smoke", "//api:api", "//proto:gen"]
    );
    assert_eq!(
        strings(&tests[1]["argv"]),
        vec!["anneal", "test", "//smoke:smoke"]
    );

    let generated = ok_json(root, &["tests-for", "api/src/gen.rs", "--json"]);
    assert_eq!(
        strings(&generated["targets"]),
        vec!["//api:api", "//smoke:smoke"]
    );
    assert_eq!(generated["tests"][0]["target"], "//api:api");
    assert_eq!(generated["tests"][0]["scope"], "direct");
    assert_eq!(generated["generated_inputs"][0]["producer"], "//proto:gen");

    let none = ok_json(root, &["tests-for", "isolated/input.txt", "--json"]);
    assert_eq!(none["owned"], true);
    assert_eq!(none["workspace_wide"], false);
    assert!(strings(&none["targets"]).is_empty());
    assert!(none["tests"].as_array().unwrap().is_empty());
    let none_human = ok(root, &["tests-for", "isolated/input.txt"]);
    assert!(
        none_human.contains("no test-capable targets affected"),
        "{none_human}"
    );

    // Unowned path triggers conservative workspace-wide fallback across all test-capable targets.
    let fallback = ok_json(root, &["tests-for", "flake.nix", "--json"]);
    assert_eq!(fallback["owned"], false);
    assert!(fallback["package"].is_null());
    assert_eq!(fallback["workspace_wide"], true);
    assert_eq!(
        strings(&fallback["targets"]),
        vec!["//api:api", "//other:other_test", "//smoke:smoke"]
    );
    for entry in fallback["tests"].as_array().unwrap() {
        assert_eq!(entry["scope"], "workspace_wide", "{entry}");
        assert!(strings(&entry["path"]).is_empty(), "{entry}");
        assert!(
            entry["reason"].as_str().unwrap().contains("workspace-wide"),
            "{entry}"
        );
    }
    assert!(!root.join(".anneal").exists());
}

#[test]
fn polyglot_example_discovery_reports_data_routes_and_is_deterministic() {
    let root = polyglot_root();
    let had_anneal = root.join(".anneal").exists();

    let first = ok(&root, &["describe", "--json"]);
    let second = ok(&root, &["describe", "--json"]);
    assert_eq!(first, second, "describe JSON must be deterministic");

    let all: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(
        strings(&all["targets"]),
        vec![
            "//api:api",
            "//api:ts_types",
            "//config:app_config",
            "//config:config_check",
            "//release:bundle",
            "//release:image",
            "//release:smoke",
            "//web:web",
        ]
    );

    let web = ok_json(&root, &["describe", "//web:web", "--json"]);
    let web_desc = &web["descriptions"][0];
    assert_eq!(web_desc["kind"], "pnpm_workspace");
    assert_eq!(strings(&web_desc["supports"]), vec!["test", "build"]);
    assert_eq!(
        strings(&web_desc["deps"]),
        vec!["//api:ts_types", "//config:app_config"]
    );
    let web_routes = web_desc["generated_inputs"].as_array().unwrap();
    assert_eq!(web_routes.len(), 2, "{web_routes:?}");
    assert_eq!(
        web_routes[0]["path"],
        "web/packages/app/generated/app-config.json"
    );
    assert_eq!(web_routes[0]["producer"], "//config:app_config");
    assert_eq!(
        web_routes[1]["path"],
        "web/packages/client/generated/api-types.ts"
    );
    assert_eq!(web_routes[1]["producer"], "//api:ts_types");

    let api_gen = ok_json(
        &root,
        &["owners", "api/crates/core/generated/app.json", "--json"],
    );
    assert_eq!(api_gen["package"], "//api");
    assert_eq!(
        strings(&api_gen["targets"]),
        vec!["//api:api", "//api:ts_types"]
    );
    assert_eq!(
        api_gen["generated_inputs"][0]["producer"],
        "//config:app_config"
    );
    assert_eq!(api_gen["generated_inputs"][0]["consumer"], "//api:api");
    assert_eq!(api_gen["generated_inputs"][0]["attr"], "data");

    let web_deps = ok_json(&root, &["deps", "//web:web", "--json"]);
    assert_eq!(
        strings(&web_deps["targets"]),
        vec!["//api:ts_types", "//config:app_config"]
    );

    let cfg_rdeps = ok_json(&root, &["rdeps", "//config:app_config", "--json"]);
    assert_eq!(
        strings(&cfg_rdeps["targets"]),
        vec![
            "//api:api",
            "//config:config_check",
            "//release:bundle",
            "//release:image",
            "//web:web",
        ]
    );

    let cfg_tests = ok_json(&root, &["tests-for", "config/app.ncl", "--json"]);
    assert_eq!(cfg_tests["workspace_wide"], false);
    assert_eq!(
        strings(&cfg_tests["targets"]),
        vec![
            "//api:api",
            "//config:config_check",
            "//release:smoke",
            "//web:web",
        ]
    );
    assert_eq!(cfg_tests["tests"][0]["target"], "//config:config_check");
    assert_eq!(cfg_tests["tests"][0]["scope"], "direct");

    let unowned_tests = ok_json(&root, &["tests-for", "anneal.toml", "--json"]);
    assert_eq!(unowned_tests["owned"], false);
    assert_eq!(unowned_tests["workspace_wide"], true);
    assert_eq!(
        strings(&unowned_tests["targets"]),
        vec![
            "//api:api",
            "//config:config_check",
            "//release:smoke",
            "//web:web",
        ]
    );

    assert_eq!(
        root.join(".anneal").exists(),
        had_anneal,
        "discovery must not create .anneal in examples/polyglot"
    );
}

#[test]
fn impact_traces_generation_and_separates_required_policy_without_git_or_tools() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let example = polyglot_root().parent().unwrap().join("api-client");
    for file in [
        "api/BUILD.anneal",
        "web/BUILD.anneal",
        "codegen/BUILD.anneal",
        "anneal.toml",
    ] {
        write_file(root, file, &fs::read_to_string(example.join(file)).unwrap());
    }
    let query = |path: &str| ok_json(root, &["impact", path, "--json"]);
    let report = query("./api/schema.py");
    assert_eq!(report["package"], "//api");
    assert_eq!(report["affected"][0]["explicit_input"], true);
    assert_eq!(
        strings(&report["affected"][2]["chain"]),
        ["//api:schema", "//codegen:client", "//web:app"]
    );
    assert_eq!(report["required"][0]["target"], "//web:app");
    assert_eq!(report["required"][0]["kind"], "test");
    let routes = report["downstream_routes"].as_array().unwrap();
    assert_eq!(routes.len(), 2);
    assert_eq!(routes[0]["path"], "codegen/item.json");
    assert_eq!(routes[1]["path"], "web/client");
    assert_eq!(
        routes[1]["refresh"],
        "anneal materialize //web:app --refresh"
    );
    let generated = query("web/client/item.mjs");
    assert_eq!(
        generated["generated_inputs"][0]["producer"],
        "//codegen:client"
    );
    assert_eq!(generated["affected"].as_array().unwrap().len(), 1);
    assert_eq!(generated["required"], serde_json::json!([]));
    assert!(ok(root, &["impact", "api/schema.py"])
        .contains("//api:schema → //codegen:client → //web:app"));
    assert!(!root.join(".anneal").exists());
}

#[test]
fn impact_excludes_other_producers_and_does_not_invent_edges_for_unowned_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    assert_eq!(
        ok_json(root, &["impact", "a", "--json"])["configured"],
        false
    );
    for pkg in ["left", "right"] {
        write_file(
            root,
            &format!("{pkg}/BUILD"),
            r#"genrule(name="g", outs=["x"], cmd="false")"#,
        );
    }
    write_file(
        root,
        "client/BUILD",
        r#"cargo_workspace(name="app", data={"//left:g":"left.txt","//right:g":"right.txt"})"#,
    );
    write_file(
        root,
        "compat/BUILD",
        r#"command_test(name="old", cmd="false")"#,
    );
    write_file(
        root,
        "anneal.toml",
        r#"[[verify.required]]
target="//compat:old"
kind="test"
when=["//left:g"]
"#,
    );
    let r = ok_json(root, &["impact", "left/input", "--json"]);
    assert_eq!(r["affected"].as_array().unwrap().len(), 2);
    assert_eq!(r["required"][0]["target"], "//compat:old");
    assert_eq!(r["downstream_routes"].as_array().unwrap().len(), 1);
    assert_eq!(r["downstream_routes"][0]["path"], "client/left.txt");
    let fallback = ok_json(root, &["impact", "unowned", "--json"]);
    assert_eq!(fallback["workspace_wide"], true);
    assert_eq!(fallback["affected"].as_array().unwrap().len(), 4);
    assert_eq!(fallback["downstream_routes"], serde_json::json!([]));
    err_json(root, &["impact", "../outside", "--json"]);
    assert!(!root.join(".anneal").exists());
}

#[test]
fn impact_prefers_explicit_schema_over_a_release_in_the_same_package() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_file(
        root,
        "api/BUILD",
        r#"
genrule(name="archive", srcs=["old.proto"], outs=["old"], cmd="false")
genrule(name="current", srcs=["new.proto"], outs=["new"], cmd="false")
command_test(name="check", deps=["//api:archive","//api:current"], cmd="false")
"#,
    );
    let report = ok_json(root, &["impact", "api/new.proto", "--json"]);
    let targets = &report["affected"];
    assert_eq!(
        strings(&targets[1]["chain"]),
        ["//api:current", "//api:check"]
    );
    assert_eq!(targets[1]["via_explicit_input"], true);
    assert_eq!(targets[2]["target"], "//api:archive");
    assert_eq!(targets[2]["via_explicit_input"], false);
}

#[test]
fn typecheck_policy_points_to_the_check_action() {
    let tmp = common::workspace(&[
        (
            "web/BUILD",
            r#"npm_workspace(name="app",scripts={"typecheck":{"kind":"build"}})"#,
        ),
        (
            "anneal.toml",
            "[[verify.required]]\ntarget='//web:app'\nkind='build'\n",
        ),
    ]);
    let root = tmp.path();
    let report = err_json(root, &["impact", "web/client.ts", "--json"]);
    assert!(
        report["error"].to_string().contains("typecheck script"),
        "{report}"
    );
}

#[test]
fn owners_separates_the_nearest_package_from_possible_enclosing_readers() {
    let tmp = common::workspace(&[
        (
            "BUILD",
            r#"cargo_workspace(name="ws")
command_test(name="other",cmd="true")"#,
        ),
        ("member/BUILD", r#"command_test(name="docs",cmd="true")"#),
    ]);
    let root = tmp.path();
    let report = ok_json(root, &["owners", "member/src/lib.rs", "--json"]);
    assert_eq!(strings(&report["targets"]), vec!["//member:docs"]);
    assert_eq!(strings(&report["enclosing_readers"]), vec!["//:ws"]);
}
