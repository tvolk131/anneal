use std::fs;
use std::path::Path;

use anneal_action::Action;
use anneal_analysis::Analyzer;
use anneal_core::{Configuration, Label, Platform};
use anneal_exec::LocalExecutor;
use anneal_loader::load_package;
use anneal_rules::builtin_rules;

const PACKAGE: &str = include_str!("fixtures/pnpm-external/package.json");
const LOCK: &str = include_str!("fixtures/pnpm-external/pnpm-lock.yaml");
const PACKAGES: usize = 52;

fn analyze(root: &Path, exec: &LocalExecutor) -> Vec<Action> {
    analyze_for(root, exec, "host")
}

fn analyze_for(root: &Path, exec: &LocalExecutor, triple: &str) -> Vec<Action> {
    let registry = builtin_rules();
    let config = Configuration::new(Platform::new("host", triple), Default::default());
    let graph = load_package(root, "web", &registry).unwrap();
    Analyzer::new(&graph, &registry, &config, root, exec.cas())
        .with_host_toolchains(std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none())
        .analyze(&Label::parse("//web:web").unwrap())
        .unwrap()
        .actions()
        .cloned()
        .collect()
}

#[test]
fn store_seed_tracks_workspace_config_platform_and_tools() {
    let tmp = fixture();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let key = |triple| {
        let seed = analyze_for(tmp.path(), &exec, triple)
            .into_iter()
            .find(|a| a.name().starts_with("pnpm_workspace store-seed"))
            .unwrap();
        assert!(seed.toolchains().contains_key("node"));
        assert!(seed.toolchains().contains_key("posix-runtime"));
        assert!(!seed.inputs().contains_key("package.json"));
        assert!(seed.inputs()["pnpm-lock.yaml"].writable);
        anneal_action::action_digest(&seed)
    };
    let host = key("host");
    assert_ne!(host, key("other-target"));
    fs::write(
        tmp.path().join("web/pnpm-workspace.yaml"),
        "packages: ['.']\n",
    )
    .unwrap();
    assert_ne!(host, key("host"));
}

fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let web = root.join("web");
    fs::create_dir(&web).unwrap();
    fs::write(web.join("package.json"), PACKAGE).unwrap();
    fs::write(web.join("pnpm-lock.yaml"), LOCK).unwrap();
    fs::write(
        web.join("build.mjs"),
        include_str!("fixtures/pnpm-external/build.mjs"),
    )
    .unwrap();
    fs::write(
        web.join("BUILD"),
        r#"pnpm_workspace(
    name = "web",
    scripts = {"build": {"kind": "build", "outputs": ["formatted.md"]}},
)
"#,
    )
    .unwrap();

    tmp
}

#[test]
fn relative_workspace_root_scopes_install_to_the_checkout() {
    let install_key = |root: &Path| {
        let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
        analyze(root, &exec)
            .iter()
            .find_map(|a| a.state_owner())
            .unwrap()
            .key
            .to_hex()
    };
    if let Ok(expected) = std::env::var("ANNEAL_TEST_INSTALL_KEY") {
        assert_eq!(install_key(Path::new(".")), expected);
        return;
    }

    // Run from each checkout without changing the test runner's working directory.
    let first = fixture();
    let second = fixture();
    let keys = || {
        [first.path(), second.path()].map(|root| {
            let key = install_key(root);
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "relative_workspace_root_scopes_install_to_the_checkout",
                ])
                .current_dir(root)
                .env("ANNEAL_TEST_INSTALL_KEY", &key)
                .status()
                .unwrap();
            assert!(status.success());
            key
        })
    };
    let portable = keys();
    assert_eq!(portable[0], portable[1]);
    // An out-of-package reference can resolve differently in each checkout.
    for root in [first.path(), second.path()] {
        let local = LOCK.replacen("  .:", "  .:\n    optionalDependencies:\n      outside:\n        specifier: link:../outside\n        version: link:../outside", 1);
        assert_ne!(local, LOCK);
        fs::write(root.join("web/pnpm-lock.yaml"), local).unwrap();
    }
    let private = keys();
    assert_ne!(private[0], private[1]);
}

#[test]
fn every_locked_package_has_a_distinct_fetch_output() {
    let tmp = fixture();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let actions = analyze(tmp.path(), &exec);
    let paths: std::collections::BTreeSet<_> = actions
        .iter()
        .filter(|action| action.fetch_url().is_some())
        .map(|action| &action.outputs()["tgz"])
        .collect();
    assert_eq!(paths.len(), PACKAGES);
}

#[test]
fn restored_external_node_modules_match_fresh_installs_across_edits_and_reverts() {
    if std::env::var("ANNEAL_NETWORK_TESTS").as_deref() != Ok("1") {
        eprintln!("skipping: set ANNEAL_NETWORK_TESTS=1 to fetch npm packages");
        return;
    }

    let tmp = fixture();
    let root = tmp.path();
    let web = root.join("web");
    let run = |exec: &LocalExecutor, fetch_hits: usize, install_hit: bool| {
        let actions = analyze(root, exec);
        let results = exec.execute_graph(&actions).unwrap();
        for (action, result) in actions.iter().zip(&results) {
            assert!(result.success(), "{}: {result:?}", action.name());
        }

        let fetches = actions
            .iter()
            .zip(&results)
            .filter(|(action, _)| action.fetch_url().is_some());
        assert_eq!(fetches.clone().count(), PACKAGES);
        assert_eq!(
            fetches.filter(|(_, result)| result.cache_hit).count(),
            fetch_hits
        );
        let find = |prefix: &str| {
            actions
                .iter()
                .zip(&results)
                .find(|(action, _)| action.name().starts_with(prefix))
                .unwrap()
        };
        let (_, seeded) = find("pnpm_workspace store-seed");
        let (install, installed) = find("pnpm_workspace install");
        let (build, built) = find("pnpm_workspace build");
        assert_eq!(installed.cache_hit, install_hit, "install reuse");
        assert_eq!(seeded.cache_hit, install_hit, "seed reuse");
        assert_eq!(
            build.read_states().next().unwrap().key,
            install.state_owner().unwrap().key
        );
        assert!(!built.cache_hit, "the script must execute even on revert");
        let bytes = exec
            .cas()
            .get(&built.outputs["formatted.md"])
            .unwrap()
            .unwrap();
        String::from_utf8(bytes).unwrap()
    };
    let cold = || {
        let fresh = tempfile::tempdir().unwrap();
        let exec = LocalExecutor::new(fresh.path()).unwrap();
        run(&exec, 0, false)
    };

    let warm = LocalExecutor::new(root.join(".anneal")).unwrap();
    let source = web.join("source.md");
    let original = "Anneal\n======\n\n__First__\n";
    fs::write(&source, original).unwrap();
    let initial = run(&warm, 0, false);
    assert_eq!(initial, "<!-- remark@15.0.1 -->\n# Anneal\n\n**First**\n");

    fs::write(&source, "Edit\n----\n\n_Second_\n").unwrap();
    let edited = run(&warm, PACKAGES, true);
    assert_eq!(edited, cold());
    assert_eq!(edited, "<!-- remark@15.0.1 -->\n## Edit\n\n*Second*\n");

    fs::write(&source, original).unwrap();
    let reverted = run(&warm, PACKAGES, true);
    assert_eq!(reverted, cold());
    assert_eq!(reverted, initial);

    let previous_lock = LOCK.replace("15.0.1", "15.0.0").replace(
        "sha512-Eht5w30ruCXgFmxVUSlNWQ9iiimq07URKeFS3hNc8cUWy1llX4KDWfyEDZRycMc+znsN9Ux5/tJ/BFdgdOwA3A==",
        "sha512-pjlNz4qJFxiNV6nRXcZbiZerlc8FtKRHrw+yOsP5iumNrT2yBBjTDIAOxLtQ+GZ7tKJY0QVKY4J8jYNZ3ouJtw==",
    );
    fs::write(
        web.join("package.json"),
        PACKAGE.replace("15.0.1", "15.0.0"),
    )
    .unwrap();
    fs::write(web.join("pnpm-lock.yaml"), previous_lock).unwrap();
    let downgraded = run(&warm, PACKAGES - 1, false);
    assert_eq!(downgraded, cold());
    assert_eq!(
        downgraded,
        "<!-- remark@15.0.0 -->\n# Anneal\n\n**First**\n"
    );
}
