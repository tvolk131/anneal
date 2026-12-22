//! Package-manager compatibility gates at analysis time (pnpm, npm, uv).
//!
//! Each case is a minimal project that pnpm 11, npm 10 or uv accepts
//! natively. The test checks that anneal either stages every file the package
//! manager reads or refuses the project with a message that says what to
//! change. End-to-end comparisons with the native package managers live in
//! `scripts/confidence-packages/`.
//!
//! Runs under `nix develop` like the other rule tests: tools resolve through
//! `ANNEAL_TOOLCHAIN_MANIFEST`, and on a host without one through `PATH`.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use anneal_action::Action;
use anneal_cas::Cas;
use anneal_core::{AxisValues, Configuration, Label, Platform};
use anneal_rules::{
    AttrValue, Attrs, NpmWorkspace, PnpmWorkspace, PythonWorkspace, Rule, RuleError, TestContext,
};

const IS_NUMBER: &str = "  is-number@7.0.0:\n    resolution: {integrity: sha512-41Cifkg6e8TylSpdtTpeLVMqvSBEVzTttHvERD741+pnZ8ANv0004MRL43QKPDlK9cGvNp6NZWZUBlbGXYxxng==}\n    engines: {node: '>=0.12.0'}\n";

fn analyze(rule: &dyn Rule, pkg: &Path, attrs: &Attrs) -> Result<Vec<Action>, RuleError> {
    let cas = Cas::open(pkg.parent().unwrap().join(".cas")).unwrap();
    let config = Configuration::new(Platform::new("host", "host"), AxisValues::default());
    let tc =
        TestContext::new().host_toolchains(std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none());
    let label = Label::parse("//web:web").unwrap();
    let ctx = tc.context(label, attrs, &config, pkg, &cas, &[]);
    rule.analyze(&ctx).map(|a| a.actions)
}

fn error(result: Result<Vec<Action>, RuleError>) -> String {
    match result {
        Ok(_) => panic!("analysis unexpectedly succeeded"),
        Err(err) => err.to_string(),
    }
}

fn named<'a>(actions: &'a [Action], prefix: &str) -> &'a Action {
    actions
        .iter()
        .find(|a| a.name().starts_with(prefix))
        .unwrap_or_else(|| panic!("no `{prefix}` action"))
}

fn inputs(action: &Action) -> BTreeSet<String> {
    action.inputs().keys().cloned().collect()
}

fn write(pkg: &Path, rel: &str, text: &str) {
    let path = pkg.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn pnpm_project(lock_head: &str, importer: &str, packages: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let pkg = tmp.path().join("web");
    write(&pkg, "package.json", r#"{"name":"web","private":true}"#);
    write(
        &pkg,
        "pnpm-lock.yaml",
        &format!(
            "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n  excludeLinksFromLockfile: false\n\n\
             {lock_head}importers:\n\n  .:\n    dependencies:\n{importer}\npackages:\n\n{packages}"
        ),
    );
    tmp
}

fn is_number_project(lock_head: &str) -> tempfile::TempDir {
    pnpm_project(
        lock_head,
        "      is-number:\n        specifier: 7.0.0\n        version: 7.0.0\n",
        IS_NUMBER,
    )
}

fn pnpm(tmp: &tempfile::TempDir, attrs: &Attrs) -> Result<Vec<Action>, RuleError> {
    analyze(&PnpmWorkspace, &tmp.path().join("web"), attrs)
}

fn no_attrs() -> Attrs {
    Attrs::builder().build()
}

#[test]
fn pnpm_lockfile_from_another_major_is_refused() {
    let tmp = is_number_project("");
    let lock = tmp.path().join("web/pnpm-lock.yaml");
    let text = fs::read_to_string(&lock).unwrap();
    fs::write(&lock, text.replace("'9.0'", "'6.0'")).unwrap();
    let message = error(pnpm(&tmp, &no_attrs()));
    assert!(message.contains("only version 9.0"), "{message}");
    assert!(
        message.contains("pnpm install --lockfile-only"),
        "{message}"
    );
}

#[test]
fn pnpm_patches_reach_the_store_seed_and_the_install() {
    let tmp = is_number_project("patchedDependencies:\n  is-number@7.0.0: 62bb1b86\n\n");
    let pkg = tmp.path().join("web");
    write(
        &pkg,
        "pnpm-workspace.yaml",
        "patchedDependencies:\n  is-number@7.0.0: patches/is-number@7.0.0.patch\n",
    );
    let missing = error(pnpm(&tmp, &no_attrs()));
    assert!(
        missing.contains("patches/is-number@7.0.0.patch"),
        "{missing}"
    );

    write(&pkg, "patches/is-number@7.0.0.patch", "--- a/index.js\n");
    let actions = pnpm(&tmp, &no_attrs()).unwrap();
    for prefix in ["pnpm_workspace store-seed", "pnpm_workspace install"] {
        let staged = inputs(named(&actions, prefix));
        assert!(
            staged.contains("patches/is-number@7.0.0.patch"),
            "{prefix}: {staged:?}"
        );
    }
}

#[test]
fn pnpm_patch_outside_the_package_is_refused() {
    let tmp = is_number_project("");
    write(
        &tmp.path().join("web"),
        "pnpm-workspace.yaml",
        "patchedDependencies:\n  is-number@7.0.0: ../outside.patch\n",
    );
    write(tmp.path(), "outside.patch", "");
    let message = error(pnpm(&tmp, &no_attrs()));
    assert!(message.contains("../outside.patch"), "{message}");
}

#[test]
fn pnpm_pnpmfile_reaches_the_install_unless_ignored() {
    let tmp = is_number_project("pnpmfileChecksum: sha256-AAAA\n\n");
    let pkg = tmp.path().join("web");
    write(&pkg, ".pnpmfile.cjs", "module.exports = { hooks: {} };\n");
    let actions = pnpm(&tmp, &no_attrs()).unwrap();
    assert!(inputs(named(&actions, "pnpm_workspace install")).contains(".pnpmfile.cjs"));

    write(&pkg, "pnpm-workspace.yaml", "ignorePnpmfile: true\n");
    let actions = pnpm(&tmp, &no_attrs()).unwrap();
    assert!(!inputs(named(&actions, "pnpm_workspace install")).contains(".pnpmfile.cjs"));

    write(
        &pkg,
        "pnpm-workspace.yaml",
        "pnpmfile: hooks/pnpmfile.cjs\n",
    );
    assert!(error(pnpm(&tmp, &no_attrs())).contains("hooks/pnpmfile.cjs"));
    write(&pkg, "hooks/pnpmfile.cjs", "module.exports = {};\n");
    let actions = pnpm(&tmp, &no_attrs()).unwrap();
    assert!(inputs(named(&actions, "pnpm_workspace install")).contains("hooks/pnpmfile.cjs"));
}

#[test]
fn pnpm_local_tarball_reaches_the_store_seed_and_the_install() {
    let tmp = pnpm_project(
        "",
        "      builder:\n        specifier: file:vendor/builder-1.0.0.tgz\n        version: file:vendor/builder-1.0.0.tgz\n      is-number:\n        specifier: 7.0.0\n        version: 7.0.0\n",
        &format!(
            "  builder@file:vendor/builder-1.0.0.tgz:\n    resolution: {{integrity: sha512-poiyDE9NrQn/0KsRCvUsOd+K0RjCzxV7hve7ZFwtVrti/caLVu+iu3P29+iRg66FAVHy9NoKlIB2JVsT65oJAw==, tarball: file:vendor/builder-1.0.0.tgz}}\n    version: 1.0.0\n\n{IS_NUMBER}"
        ),
    );
    let message = error(pnpm(&tmp, &no_attrs()));
    assert!(message.contains("vendor/builder-1.0.0.tgz"), "{message}");

    write(&tmp.path().join("web"), "vendor/builder-1.0.0.tgz", "tgz");
    let actions = pnpm(&tmp, &no_attrs()).unwrap();
    for prefix in ["pnpm_workspace store-seed", "pnpm_workspace install"] {
        assert!(
            inputs(named(&actions, prefix)).contains("vendor/builder-1.0.0.tgz"),
            "{prefix}"
        );
    }
}

#[test]
fn pnpm_layouts_the_install_cannot_reproduce_are_refused() {
    for (yaml, expected) in [
        ("nodeLinker: pnp\n", "nodeLinker"),
        (
            "sharedWorkspaceLockfile: false\n",
            "sharedWorkspaceLockfile",
        ),
        ("modulesDir: deps\n", "modulesDir"),
        (
            "enableGlobalVirtualStore: true\n",
            "enableGlobalVirtualStore",
        ),
        (
            "configDependencies:\n  my-config: 1.0.0\n",
            "configDependencies",
        ),
    ] {
        let tmp = is_number_project("");
        write(&tmp.path().join("web"), "pnpm-workspace.yaml", yaml);
        let message = error(pnpm(&tmp, &no_attrs()));
        assert!(
            message.contains(expected) && message.contains("unsupported"),
            "{yaml}: {message}"
        );
    }
    for yaml in ["nodeLinker: hoisted\n", "nodeLinker: isolated\n"] {
        let tmp = is_number_project("");
        write(&tmp.path().join("web"), "pnpm-workspace.yaml", yaml);
        pnpm(&tmp, &no_attrs()).unwrap_or_else(|e| panic!("{yaml}: {e}"));
    }
}

#[test]
fn pnpm_approved_dependency_builds_need_an_explicit_skip() {
    let tmp = is_number_project("");
    write(
        &tmp.path().join("web"),
        "pnpm-workspace.yaml",
        "allowBuilds:\n  esbuild: true\n  sharp: false\n",
    );
    let message = error(pnpm(&tmp, &no_attrs()));
    assert!(message.contains("esbuild"), "{message}");
    assert!(!message.contains("sharp"), "{message}");
    assert!(message.contains("skip_dependency_builds"), "{message}");

    let skip = |names: &[&str]| {
        Attrs::builder()
            .value(
                "skip_dependency_builds",
                AttrValue::StringList(names.iter().map(|s| s.to_string()).collect()),
            )
            .build()
    };
    pnpm(&tmp, &skip(&["esbuild"])).unwrap();

    write(
        &tmp.path().join("web"),
        "pnpm-workspace.yaml",
        "dangerouslyAllowAllBuilds: true\n",
    );
    assert!(error(pnpm(&tmp, &skip(&["esbuild"]))).contains("skip_dependency_builds"));
    pnpm(&tmp, &skip(&["*"])).unwrap();
}

#[test]
fn pnpm_install_and_seed_check_the_toolchain_and_package_manager_pin() {
    let tmp = is_number_project("");
    let actions = pnpm(&tmp, &no_attrs()).unwrap();
    for prefix in ["pnpm_workspace store-seed", "pnpm_workspace install"] {
        let script = named(&actions, prefix).command().join("\n");
        assert!(script.contains("ANNEAL_PREFLIGHT_EOF"), "{prefix}");
        assert!(script.contains("packageManager"), "{prefix}");
    }
}

fn npm_project(npmrc: Option<&str>) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let pkg = tmp.path().join("web");
    write(&pkg, "package.json", r#"{"name":"web","private":true}"#);
    write(
        &pkg,
        "package-lock.json",
        r#"{"lockfileVersion":3,"packages":{"":{"name":"web"}}}"#,
    );
    if let Some(text) = npmrc {
        write(&pkg, ".npmrc", text);
    }
    tmp
}

fn npm(tmp: &tempfile::TempDir) -> Result<Vec<Action>, RuleError> {
    analyze(&NpmWorkspace, &tmp.path().join("web"), &no_attrs())
}

#[test]
fn npmrc_install_settings_are_staged_and_registry_settings_are_not() {
    let tmp = npm_project(None);
    let actions = npm(&tmp).unwrap();
    assert!(!inputs(named(&actions, "npm_workspace install")).contains(".npmrc"));

    let tmp = npm_project(Some(
        "registry=https://registry.npmjs.org/\n//npm.example/:_authToken=${NPM_TOKEN}\nfund=false\n",
    ));
    let actions = npm(&tmp).unwrap();
    assert!(!inputs(named(&actions, "npm_workspace install")).contains(".npmrc"));

    let tmp = npm_project(Some("legacy-peer-deps=true\nregistry=https://r.example/\n"));
    let actions = npm(&tmp).unwrap();
    assert!(inputs(named(&actions, "npm_workspace install")).contains(".npmrc"));
}

#[test]
fn npmrc_literal_secrets_and_unknown_settings_are_refused() {
    for (rc, expected) in [
        ("//npm.example/:_authToken=npm_secret\n", "_authToken"),
        ("script-shell=/bin/bash\n", "script-shell"),
        ("[section]\n", "section"),
    ] {
        let message = error(npm(&npm_project(Some(rc))));
        assert!(message.contains(expected), "{rc}: {message}");
        assert!(!message.contains("npm_secret"), "secret leaked: {message}");
    }
}

#[test]
fn npm_workspaces_and_shrinkwrap_get_their_own_messages() {
    let tmp = npm_project(None);
    write(
        &tmp.path().join("web"),
        "package.json",
        r#"{"name":"web","workspaces":["a"]}"#,
    );
    assert!(error(npm(&tmp)).contains("npm workspaces are unsupported"));

    let tmp = npm_project(None);
    write(&tmp.path().join("web"), "npm-shrinkwrap.json", "{}");
    assert!(error(npm(&tmp)).contains("npm-shrinkwrap.json is unsupported"));
}

#[test]
fn python_version_and_uv_settings_reach_only_the_environment_build() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg = tmp.path().join("web");
    write(
        &pkg,
        "pyproject.toml",
        "[project]\nname = \"app\"\nversion = \"0.1.0\"\nrequires-python = \">=3.10\"\n",
    );
    write(
        &pkg,
        "uv.lock",
        "version = 1\nrequires-python = \">=3.10\"\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\nsource = { editable = \".\" }\n",
    );
    write(&pkg, "app.py", "print('ok')\n");
    let attrs = Attrs::builder()
        .value("srcs", AttrValue::StringList(vec!["app.py".into()]))
        .value(
            "test",
            AttrValue::StringList(vec!["-c".into(), "import app".into()]),
        )
        .build();

    let env_inputs = || {
        let actions = analyze(&PythonWorkspace, &pkg, &attrs).unwrap();
        let env = inputs(named(&actions, "python_workspace env"));
        for action in &actions {
            if !action.name().starts_with("python_workspace env") {
                let staged = inputs(action);
                assert!(!staged.contains(".python-version"), "{}", action.name());
                assert!(!staged.contains("uv.toml"), "{}", action.name());
            }
        }
        env
    };
    let before = env_inputs();
    assert!(!before.contains(".python-version") && !before.contains("uv.toml"));

    write(&pkg, ".python-version", "3.13\n");
    write(&pkg, "uv.toml", "required-version = \">=0.11\"\n");
    let after = env_inputs();
    assert!(after.contains(".python-version"), "{after:?}");
    assert!(after.contains("uv.toml"), "{after:?}");
}
