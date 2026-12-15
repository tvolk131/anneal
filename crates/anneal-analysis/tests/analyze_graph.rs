//! Analysis end-to-end: load a multi-target `BUILD`, analyze it into an action
//! graph with provider threading and memoization, and execute the graph.

use anneal_analysis::{AnalysisError, Analyzer};
use anneal_core::{AxisValues, Configuration, Label, Platform};
use anneal_exec::{Executor, LocalExecutor};
use anneal_loader::load_package;
use anneal_rules::builtin_rules;

fn host_config() -> Configuration {
    Configuration::new(Platform::new("host", "host"), AxisValues::default())
}

/// A workspace on disk with one package; returns (tempdir, root path).
fn workspace(build: &str, sources: &[(&str, &str)]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let pkg = tmp.path().join("pkg");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(pkg.join("BUILD"), build).unwrap();
    for (name, contents) in sources {
        let path = pkg.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }
    tmp
}

#[test]
fn filegroup_to_genrule_threads_providers_and_executes() {
    let tmp = workspace(
        r#"
filegroup(name = "data", srcs = ["a.txt", "b.txt"])
genrule(
    name = "combined",
    deps = ["//pkg:data"],
    outs = ["combined.txt"],
    cmd = "cat $(SRCS) > $(OUTS)",
)
"#,
        &[("a.txt", "alpha\n"), ("b.txt", "beta\n")],
    );
    let root = tmp.path();

    let registry = builtin_rules();
    let graph = load_package(root, "pkg", &registry).unwrap();
    let config = host_config();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();

    let analyzer = Analyzer::new(&graph, &registry, &config, root, exec.cas());
    let combined = Label::parse("//pkg:combined").unwrap();
    let action_graph = analyzer.analyze(&combined).unwrap();

    // Dependency order: filegroup precedes genrule; only genrule contributes an action.
    assert_eq!(
        action_graph.order(),
        &[Label::parse("//pkg:data").unwrap(), combined.clone()]
    );
    assert_eq!(action_graph.action_count(), 1);

    // Execute every action in dependency order.
    let mut last = None;
    for action in action_graph.actions() {
        last = Some(exec.execute(action).unwrap());
    }
    let result = last.unwrap();
    assert!(result.success());
    // The genrule concatenated the filegroup's two provided files.
    let out = exec
        .cas()
        .get(result.outputs.get("combined.txt").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "alpha\nbeta\n");
}

#[test]
fn genrule_consumes_another_genrules_output() {
    // The chained case the action-graph model unlocks: `second` depends on `first`'s
    // *produced* output, whose digest is unknown until `first` runs.
    let tmp = workspace(
        r#"
genrule(name = "first", srcs = ["base.txt"], outs = ["first.txt"], cmd = "cat $(SRCS) > $(OUTS)")
genrule(
    name = "second",
    deps = ["//pkg:first"],
    outs = ["second.txt"],
    cmd = "cat $(SRCS) > $(OUTS); echo extra >> $(OUTS)",
)
"#,
        &[("base.txt", "hello\n")],
    );
    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "pkg", &registry).unwrap();
    let config = host_config();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();

    let analyzer = Analyzer::new(&graph, &registry, &config, root, exec.cas());
    let g = analyzer
        .analyze(&Label::parse("//pkg:second").unwrap())
        .unwrap();

    // Both genrules contribute an action; `first` precedes `second`.
    assert_eq!(
        g.order(),
        &[
            Label::parse("//pkg:first").unwrap(),
            Label::parse("//pkg:second").unwrap()
        ]
    );
    assert_eq!(g.action_count(), 2);

    // execute_graph threads `first`'s output into `second`'s input.
    let actions: Vec<_> = g.actions().cloned().collect();
    let results = exec.execute_graph(&actions).unwrap();
    let second = results.last().unwrap();
    assert!(second.success());
    let out = exec
        .cas()
        .get(second.outputs.get("second.txt").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "hello\nextra\n");
}

#[test]
fn alias_forwards_providers_through_analysis() {
    let tmp = workspace(
        r#"
filegroup(name = "data", srcs = ["x.txt"])
alias(name = "data_alias", actual = "//pkg:data")
"#,
        &[("x.txt", "x")],
    );
    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "pkg", &registry).unwrap();
    let config = host_config();
    let cas = anneal_cas::Cas::open(root.join("cas")).unwrap();

    let analyzer = Analyzer::new(&graph, &registry, &config, root, &cas);
    let g = analyzer
        .analyze(&Label::parse("//pkg:data_alias").unwrap())
        .unwrap();

    let alias_providers = g
        .providers(&Label::parse("//pkg:data_alias").unwrap())
        .unwrap();
    let data_providers = g.providers(&Label::parse("//pkg:data").unwrap()).unwrap();
    assert_eq!(
        alias_providers, data_providers,
        "alias forwards data's providers"
    );
    assert_eq!(action_count_for_files(alias_providers), 1);
}

fn action_count_for_files(p: &anneal_rules::ProviderSet) -> usize {
    p.files.as_ref().map(|fs| fs.files.len()).unwrap_or(0)
}

#[test]
fn diamond_dependency_is_analyzed_once() {
    // Two genrules both depend on the same filegroup; analyzing a top alias that
    // points at one of them still visits the filegroup exactly once.
    let tmp = workspace(
        r#"
filegroup(name = "data", srcs = ["a.txt"])
genrule(name = "left", deps = ["//pkg:data"], outs = ["l.txt"], cmd = "cat $(SRCS) > $(OUTS)")
genrule(name = "right", deps = ["//pkg:data"], outs = ["r.txt"], cmd = "cat $(SRCS) > $(OUTS)")
"#,
        &[("a.txt", "a")],
    );
    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "pkg", &registry).unwrap();
    let config = host_config();
    let cas = anneal_cas::Cas::open(root.join("cas")).unwrap();
    let analyzer = Analyzer::new(&graph, &registry, &config, root, &cas);

    // Analyze "left"; the filegroup appears exactly once in the order.
    let g = analyzer
        .analyze(&Label::parse("//pkg:left").unwrap())
        .unwrap();
    let data = Label::parse("//pkg:data").unwrap();
    assert_eq!(g.order().iter().filter(|l| **l == data).count(), 1);
}

#[test]
fn missing_dependency_is_reported() {
    let tmp = workspace(
        r#"genrule(name = "g", deps = ["//pkg:nope"], outs = ["o"], cmd = "true")"#,
        &[],
    );
    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "pkg", &registry).unwrap();
    let config = host_config();
    let cas = anneal_cas::Cas::open(root.join("cas")).unwrap();
    let analyzer = Analyzer::new(&graph, &registry, &config, root, &cas);

    let err = analyzer
        .analyze(&Label::parse("//pkg:g").unwrap())
        .unwrap_err();
    assert!(matches!(err, AnalysisError::MissingTarget(l) if l.target() == "nope"));
}

#[test]
fn duplicate_generated_output_paths_are_rejected() {
    let tmp = workspace(
        r#"
genrule(name = "left", outs = ["shared.txt"], cmd = "printf left > $(OUTS)")
genrule(name = "right", outs = ["shared.txt"], cmd = "printf right > $(OUTS)")
genrule(
    name = "root",
    deps = ["//pkg:left", "//pkg:right"],
    outs = ["root.txt"],
    cmd = "cat $(SRCS) > $(OUTS)",
)
"#,
        &[],
    );
    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "pkg", &registry).unwrap();
    let config = host_config();
    let cas = anneal_cas::Cas::open(root.join("cas")).unwrap();
    let analyzer = Analyzer::new(&graph, &registry, &config, root, &cas);

    let err = analyzer
        .analyze(&Label::parse("//pkg:root").unwrap())
        .unwrap_err();
    assert!(
        matches!(
            err,
            AnalysisError::GeneratedOutputCollision { ref path, .. }
                if path == &std::path::PathBuf::from("pkg/shared.txt")
        ),
        "expected generated-output collision, got {err}"
    );
}

#[test]
fn generated_output_paths_must_not_shadow_source_artifacts() {
    let tmp = workspace(
        r#"
filegroup(name = "source", srcs = ["existing.txt"])
genrule(name = "generated", outs = ["existing.txt"], cmd = "printf generated > $(OUTS)")
genrule(
    name = "root",
    deps = ["//pkg:source", "//pkg:generated"],
    outs = ["root.txt"],
    cmd = "cat $(SRCS) > $(OUTS)",
)
"#,
        &[("existing.txt", "source\n")],
    );
    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "pkg", &registry).unwrap();
    let config = host_config();
    let cas = anneal_cas::Cas::open(root.join("cas")).unwrap();
    let analyzer = Analyzer::new(&graph, &registry, &config, root, &cas);

    let err = analyzer
        .analyze(&Label::parse("//pkg:root").unwrap())
        .unwrap_err();
    assert!(
        matches!(
            err,
            AnalysisError::GeneratedOutputShadowsSource { ref path, .. }
                if path == &std::path::PathBuf::from("pkg/existing.txt")
        ),
        "expected generated-output source shadow, got {err}"
    );
}

#[test]
fn generated_output_paths_must_not_shadow_existing_paths_observed_during_analysis() {
    let tmp = workspace(
        r#"
cargo_workspace(name = "ws")
genrule(name = "generated", outs = ["tests"], cmd = "printf generated > $(OUTS)")
genrule(
    name = "root",
    deps = ["//pkg:ws", "//pkg:generated"],
    outs = ["root.txt"],
    cmd = "true",
)
"#,
        &[
            (
                "Cargo.toml",
                r#"
[package]
name = "pkg"
version = "0.1.0"
edition = "2021"
"#,
            ),
            ("src/lib.rs", "pub fn value() -> u8 { 1 }\n"),
            ("tests/.keep", ""),
        ],
    );
    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "pkg", &registry).unwrap();
    let config = host_config();
    let cas = anneal_cas::Cas::open(root.join("cas")).unwrap();
    let analyzer = Analyzer::new(&graph, &registry, &config, root, &cas);

    let err = analyzer
        .analyze(&Label::parse("//pkg:root").unwrap())
        .unwrap_err();
    assert!(
        matches!(
            err,
            AnalysisError::GeneratedOutputShadowsSource { ref path, .. }
                if path == &std::path::PathBuf::from("pkg/tests")
        ),
        "expected generated-output source shadow from an existence probe, got {err}"
    );
}

#[test]
fn dependency_cycle_is_detected() {
    // Two aliases pointing at each other form a cycle.
    let tmp = workspace(
        r#"
alias(name = "a", actual = "//pkg:b")
alias(name = "b", actual = "//pkg:a")
"#,
        &[],
    );
    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "pkg", &registry).unwrap();
    let config = host_config();
    let cas = anneal_cas::Cas::open(root.join("cas")).unwrap();
    let analyzer = Analyzer::new(&graph, &registry, &config, root, &cas);

    let err = analyzer
        .analyze(&Label::parse("//pkg:a").unwrap())
        .unwrap_err();
    assert!(
        matches!(err, AnalysisError::Cycle(_)),
        "expected a cycle, got {err}"
    );
}

#[test]
fn alias_forwards_providers_but_routes_nothing_across_packages() {
    // A consumer genrule routes a generated file; an alias in ANOTHER package points at
    // it. The alias forwards the consumer's providers (so it's usable as a dep) but routes
    // NOTHING: it emits no actions, hence no `mirror_to_tree` inputs, hence an empty
    // derived routed view. The wrong cross-package re-home is structurally impossible now,
    // not avoided by a special case.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::write(
        root.join("pkg/BUILD"),
        "genrule(name = \"gen\", outs = [\"config.json\"], cmd = \"printf '{}' > $(OUTS)\")\n\
         genrule(name = \"consumer\", deps = [\"//pkg:gen\"], outs = [\"out.txt\"], \
         cmd = \"cat config.json > $(OUTS)\")\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("other")).unwrap();
    std::fs::write(
        root.join("other/BUILD"),
        "alias(name = \"al\", actual = \"//pkg:consumer\")\n",
    )
    .unwrap();

    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let al = Label::parse("//other:al").unwrap();
    let graph = anneal_loader::load_closure(root, &al, &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &host_config(), root, exec.cas())
        .analyze(&al)
        .unwrap();

    // The consumer routes the generated config.json, re-homed into ITS package.
    let consumer = Label::parse("//pkg:consumer").unwrap();
    let consumer_routed = g.routed_data(&consumer).expect("consumer analyzed");
    assert_eq!(
        consumer_routed.len(),
        1,
        "consumer routes one generated file"
    );
    assert_eq!(
        consumer_routed[0].path,
        std::path::PathBuf::from("pkg/config.json")
    );

    // The alias forwards the consumer's providers verbatim...
    assert_eq!(
        g.providers(&al),
        g.providers(&consumer),
        "alias forwards providers"
    );
    // ...but routes nothing (no actions => no mirror_to_tree inputs => empty view).
    assert!(
        g.routed_data(&al).expect("alias analyzed").is_empty(),
        "alias routes nothing across packages"
    );
}

#[test]
fn genrule_out_dirs_produces_and_routes_tree_artifacts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::write(
        root.join("pkg/BUILD"),
        "genrule(\n    name = \"gen_tree\",\n    out_dirs = [\"bundle\"],\n    \
         cmd = \"mkdir -p bundle/nested && printf 'hello-tree' > bundle/nested/msg.txt\",\n    \
         deterministic = True,\n)\n\
         genrule(\n    name = \"consume_tree\",\n    deps = [\"//pkg:gen_tree\"],\n    \
         outs = [\"out.txt\"],\n    cmd = \"cat bundle/nested/msg.txt > $(OUTS)\",\n    \
         deterministic = True,\n)\n",
    )
    .unwrap();

    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//pkg:consume_tree").unwrap();
    let graph = load_package(root, "pkg", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &host_config(), root, exec.cas())
        .analyze(&label)
        .unwrap();
    let actions: Vec<_> = g.actions().cloned().collect();

    let first = exec.execute_graph(&actions).unwrap();
    assert!(first.iter().all(|r| r.success()));
    let out_digest = first.last().unwrap().outputs.get("out.txt").unwrap();
    assert_eq!(exec.cas().get(out_digest).unwrap().unwrap(), b"hello-tree");

    let second = exec.execute_graph(&actions).unwrap();
    assert!(second.iter().all(|r| r.cache_hit));
}

#[test]
fn generated_output_paths_must_not_shadow_build_anneal_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg/build")).unwrap();
    std::fs::write(
        root.join("pkg/BUILD.anneal"),
        "genrule(name = \"bad\", outs = [\"BUILD.anneal\"], cmd = \"printf x > $(OUTS)\")\n",
    )
    .unwrap();

    let registry = builtin_rules();
    let graph = load_package(root, "pkg", &registry).unwrap();
    let config = host_config();
    let cas = anneal_cas::Cas::open(root.join("cas")).unwrap();
    let analyzer = Analyzer::new(&graph, &registry, &config, root, &cas);

    let err = analyzer
        .analyze(&Label::parse("//pkg:bad").unwrap())
        .unwrap_err();
    assert!(
        matches!(
            err,
            AnalysisError::GeneratedOutputShadowsSource { ref path, .. }
                if path == &std::path::PathBuf::from("pkg/BUILD.anneal")
        ),
        "expected GeneratedOutputShadowsSource for pkg/BUILD.anneal, got {err}"
    );
}
