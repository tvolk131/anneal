//! Analyze the real Prost/Tonic example without fetching or compiling its registry dependencies.

use std::fs;
use std::path::Path;

use anneal_action::{action_digest, Action, ArtifactKind, CachePolicy, InputSource};
use anneal_analysis::{ActionGraph, Analyzer};
use anneal_core::{AxisValues, Configuration, Label, Platform};
use anneal_exec::LocalExecutor;
use anneal_loader::load_closure;
use anneal_rules::builtin_rules;

fn fixture() -> tempfile::TempDir {
    // Keep edits local and exclude any materialized bindings or Cargo artifacts.
    let root = tempfile::tempdir().unwrap();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/protobuf");
    for file in [
        "protobuf.bzl",
        "schema/BUILD",
        "schema/greeting.proto",
        "schema/common/person.proto",
        "generator/BUILD",
        "generator/Cargo.toml",
        "generator/Cargo.lock",
        "generator/src/main.rs",
        "app/BUILD",
        "app/Cargo.toml",
        "app/Cargo.lock",
        "app/src/lib.rs",
    ] {
        let dest = root.path().join(file);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(example.join(file), dest).unwrap();
    }
    root
}

fn analyze(root: &Path) -> ActionGraph {
    let registry = builtin_rules();
    let app = Label::parse("//app:greetings").unwrap();
    let graph = load_closure(root, &app, &registry).unwrap();
    let cfg = Configuration::new(Platform::new("host", "host"), AxisValues::default());
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .analyze(&app)
        .unwrap()
}

fn generation(graph: &ActionGraph) -> &Action {
    graph
        .actions()
        .find(|a| a.name() == "genrule //schema:bindings")
        .unwrap()
}

#[test]
fn compiled_generator_routes_a_module_tree_to_cargo_build_and_test() {
    let root = fixture();
    let graph = analyze(root.path());
    let generate = generation(&graph);
    assert_eq!(generate.cache_policy(), CachePolicy::Deterministic);
    assert!(!generate.allows_network());
    assert_eq!(generate.env()["PROTO_ENTRY"], "greeting.proto");
    assert_eq!(generate.env()["PROTO_OUT_DIR"], "generated/bindings");
    assert_eq!(generate.inputs().len(), 3);
    for path in ["greeting.proto", "common/person.proto"] {
        assert!(matches!(
            generate.inputs()[path].source,
            InputSource::Blob(_)
        ));
    }
    let tool = &generate.inputs()["proto-gen"];
    assert_eq!(tool.kind, ArtifactKind::Executable);
    assert!(matches!(&tool.source, InputSource::Output { action, .. }
        if action == "cargo_workspace build //generator:generator"));
    assert_eq!(
        generate.output_kind("generated/bindings"),
        ArtifactKind::Tree
    );

    for name in [
        "cargo_workspace build //app:greetings",
        "cargo_workspace test-compile //app:greetings unit",
    ] {
        let consumer = graph.actions().find(|a| a.name() == name).unwrap();
        let bindings = &consumer.inputs()["generated"];
        assert_eq!(bindings.kind, ArtifactKind::Tree);
        assert!(bindings.mirror_to_tree);
        assert_eq!(
            bindings.source,
            InputSource::Output {
                action: generate.name().to_owned(),
                name: "generated/bindings".to_owned(),
            }
        );
    }
}

#[test]
fn multiple_bindings_in_one_package_have_distinct_output_trees() {
    let root = fixture();
    let schema = root.path().join("schema/BUILD");
    let mut build = fs::read_to_string(&schema).unwrap();
    build.push_str(
        r#"
rust_proto(
    name = "people",
    generator = "//generator:generator",
    src = "common/person.proto",
)
"#,
    );
    fs::write(schema, build).unwrap();
    fs::write(
        root.path().join("app/BUILD"),
        r#"cargo_workspace(name = "greetings", data = ["//schema:bindings", "//schema:people"])"#,
    )
    .unwrap();
    let graph = analyze(root.path());
    let consumer = graph
        .actions()
        .find(|a| a.name() == "cargo_workspace build //app:greetings")
        .unwrap();
    for target in ["bindings", "people"] {
        let name = format!("genrule //schema:{target}");
        let generate = graph.actions().find(|a| a.name() == name).unwrap();
        let path = format!("generated/{target}");
        assert_eq!(generate.env()["PROTO_OUT_DIR"], path);
        assert_eq!(generate.outputs()[&path], Path::new(&path));
        assert_eq!(generate.output_kind(&path), ArtifactKind::Tree);
        assert_eq!(
            consumer.inputs()[&path].source,
            InputSource::Output {
                action: name,
                name: path
            }
        );
    }
}

#[test]
fn only_declared_proto_inputs_affect_generation() {
    let root = fixture();
    let digest = || action_digest(generation(&analyze(root.path())));
    let before = digest();
    fs::write(
        root.path().join("schema/unrelated.proto"),
        "message Other {}",
    )
    .unwrap();
    assert_eq!(before, digest());
    let import = root.path().join("schema/common/person.proto");
    let edited = fs::read_to_string(&import).unwrap() + "\nmessage Team {}\n";
    fs::write(import, edited).unwrap();
    assert_ne!(before, digest());
}
