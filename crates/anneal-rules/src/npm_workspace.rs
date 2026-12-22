//! Single-package npm ci. Resolve registry bytes only via fixed-output fetches.
//! Only the install action sees the rewritten lockfile. The install publishes an
//! immutable `node_modules` tree (`local_extraction`, exposed under `[env]`) that
//! scripts consume read-only without shared writable state. Sibling or cross-package
//! targets can also share one installation via `node_modules = "//pkg:target[env]"`.
use crate::pnpm_workspace::{script_actions, NodeModules};
use crate::providers::{Artifact, ArtifactSource, FileSet};
use crate::toolchain::{resolve_base_runtime, resolve_toolchain};
use crate::{Analysis, AttrSchema, AttrType, Rule, RuleContext, RuleError};
use anneal_action::{Action, ActionBuilder, ArtifactKind, Toolchain};
use anneal_core::{Digest, Label, Sha512Digest};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

mod scripts;

const SCHEMA: &[AttrSchema] = &[
    AttrSchema::optional("src", AttrType::Label),
    AttrSchema::optional("subdir", AttrType::String),
    AttrSchema::optional("srcs", AttrType::StringList),
    AttrSchema::optional("scripts", AttrType::Dict),
    AttrSchema::optional("data", AttrType::LabelOrMap),
    AttrSchema::optional("node_modules", AttrType::Label),
    AttrSchema::optional("services", AttrType::LabelList),
    AttrSchema::optional("test_network", AttrType::String),
    AttrSchema::optional("env", AttrType::Dict),
];

pub struct NpmWorkspace;

// Linux sandboxes with a Nix toolchain have no /usr/bin/env. Point the
// installed package CLIs at the same pinned Node that runs npm. Only edit
// files in the private install, preserving symlinks and executable bits.
const FIX_NODE_BINS: &str = r##"
const fs = require('node:fs');
const path = require('node:path');
const bin = 'node_modules/.bin';
if (!fs.existsSync('/usr/bin/env') && fs.existsSync(bin)) {
    const root = fs.realpathSync('node_modules') + path.sep;
    for (const name of fs.readdirSync(bin)) {
        const file = fs.realpathSync(path.join(bin, name));
        if (!file.startsWith(root)) throw Error('npm bin escapes node_modules');
        const data = fs.readFileSync(file);
        const prefix = '#!/usr/bin/env node';
        if (data.subarray(0, prefix.length).toString() === prefix &&
            [10, 13].includes(data[prefix.length])) {
            fs.writeFileSync(file, Buffer.concat([
                Buffer.from('#!' + process.execPath), data.subarray(prefix.length)
            ]));
        }
    }
}
"##;

fn error(msg: impl std::fmt::Display) -> RuleError {
    RuleError::Message(format!("npm_workspace: {msg}"))
}

struct Archive {
    key: String,
    url: String,
    digest: Sha512Digest,
}

fn local_lock(text: &str) -> Result<(Vec<u8>, BTreeMap<String, Archive>), RuleError> {
    let mut lock: Value = serde_json::from_str(text).map_err(error)?;
    if !matches!(lock["lockfileVersion"].as_u64(), Some(2 | 3)) || !lock["packages"][""].is_object()
    {
        return Err(error(
            "expected package-lock.json v2 or v3 with a root package",
        ));
    }
    // The v2 dependencies section duplicates the packages map for npm 6.
    // Keep a single, authoritative set of local tarball URLs for npm ci.
    lock.as_object_mut().unwrap().remove("dependencies");
    lock["lockfileVersion"] = Value::from(3);
    let mut archives = BTreeMap::new();
    for (path, pkg) in lock["packages"].as_object_mut().unwrap() {
        if path.is_empty() {
            if pkg.get("workspaces").is_some() {
                return Err(error("workspace members are not supported"));
            }
            continue;
        }
        if !path.starts_with("node_modules/")
            || path
                .split('/')
                .any(|p| matches!(p, "" | "." | "..") || p.contains('\\'))
            || pkg["link"] == true
            || pkg["inBundle"] == true
        {
            return Err(error(format!(
                "unsupported dependency path or link {path:?}"
            )));
        }
        let url = pkg["resolved"]
            .as_str()
            .filter(|u| u.starts_with("https://registry.npmjs.org/") && u.ends_with(".tgz"))
            .ok_or_else(|| error(format!("{path} needs an HTTPS npm registry tarball")))?;
        let integrity = pkg["integrity"]
            .as_str()
            .ok_or_else(|| error(format!("{path} lacks integrity")))?;
        let digest = Sha512Digest::from_sri(integrity)
            .map_err(|e| error(format!("{path} needs SHA-512 integrity: {e}")))?;
        let key = Digest::of(integrity.as_bytes()).to_hex();
        let file = format!(".anneal-npm/{key}.tgz");
        archives.entry(file.clone()).or_insert_with(|| Archive {
            key,
            url: url.to_owned(),
            digest,
        });
        pkg["resolved"] = Value::String(format!("file:{file}"));
    }
    Ok((serde_json::to_vec(&lock).map_err(error)?, archives))
}

/// `.npmrc` keys that change what `npm ci --offline --ignore-scripts` installs
/// from a pinned lockfile. The install receives exactly these lines.
const NPMRC_INSTALL_KEYS: &[&str] = &[
    "bin-links",
    "cpu",
    "engine-strict",
    "include",
    "install-links",
    "install-strategy",
    "legacy-peer-deps",
    "libc",
    "omit",
    "os",
    "strict-peer-deps",
];

/// `.npmrc` keys with no effect on a pinned offline install or a declared
/// script: registry selection, credentials, transport, publishing, output and
/// `npm install` defaults. Anneal fetches each locked URL itself.
const NPMRC_IGNORED_KEYS: &[&str] = &[
    "access",
    "always-auth",
    "audit",
    "audit-level",
    "ca",
    "cafile",
    "color",
    "email",
    "fetch-retries",
    "fetch-retry-factor",
    "fetch-retry-maxtimeout",
    "fetch-retry-mintimeout",
    "fetch-timeout",
    "foreground-scripts",
    "fund",
    "git-tag-version",
    "https-proxy",
    "ignore-scripts",
    "lockfile-version",
    "loglevel",
    "maxsockets",
    "message",
    "noproxy",
    "offline",
    "package-lock",
    "prefer-offline",
    "prefer-online",
    "progress",
    "provenance",
    "proxy",
    "registry",
    "save",
    "save-exact",
    "save-prefix",
    "sign-git-tag",
    "strict-ssl",
    "tag-version-prefix",
    "unicode",
    "update-notifier",
];

/// Validate a project `.npmrc` and return the lines the install must see.
///
/// Unknown keys fail instead of being dropped, because npm would honor them.
/// Credentials must be `${VAR}` references: unscoped scripts receive the
/// package's files, so a literal token would be copied into the store.
fn install_npmrc(text: &str) -> Result<Option<String>, RuleError> {
    let mut kept = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.starts_with('[') {
            return Err(error(format!(".npmrc section {line:?} is unsupported")));
        }
        let (key, value) = line.split_once('=').unwrap_or((line, "true"));
        let key = key.trim();
        let value = value.trim();
        let setting = key.rsplit(':').next().unwrap_or(key);
        let credential = ["_authToken", "_auth", "_password", "password"].contains(&setting);
        if credential {
            let reference = value
                .strip_prefix("${")
                .and_then(|v| v.strip_suffix('}'))
                .is_some_and(|name| !name.is_empty() && !name.contains(['$', '{', '}']));
            if !reference {
                return Err(error(format!(
                    ".npmrc sets a literal `{key}`; use an environment reference such as \
                     `${{NPM_TOKEN}}` so the credential is never copied into the store"
                )));
            }
            continue;
        }
        if key.starts_with("//") || key.ends_with(":registry") {
            // Per-registry transport settings and scoped registries.
            continue;
        }
        if NPMRC_INSTALL_KEYS.contains(&key) {
            if value.contains("${") {
                return Err(error(format!(
                    ".npmrc setting `{key}` reads the environment; the install would \
                     depend on the caller's variables"
                )));
            }
            kept.push_str(&format!("{key}={value}\n"));
        } else if !NPMRC_IGNORED_KEYS.contains(&key) && !key.starts_with("init-") {
            return Err(error(format!(
                ".npmrc setting `{key}` is unsupported; Anneal would not apply it"
            )));
        }
    }
    Ok((!kept.is_empty()).then_some(kept))
}

pub(super) fn with_env(
    builder: ActionBuilder,
    node: &Toolchain,
    runtime: &Toolchain,
) -> ActionBuilder {
    builder
        .toolchain(node.clone())
        .toolchain(runtime.clone())
        .env("npm_config_offline", "true")
        .env("npm_config_ignore_scripts", "true")
        .env("npm_config_audit", "false")
        .env("npm_config_fund", "false")
        .env("npm_config_update_notifier", "false")
}

impl Rule for NpmWorkspace {
    fn kind(&self) -> &'static str {
        "npm_workspace"
    }
    fn schema(&self) -> &'static [AttrSchema] {
        SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let package = ctx.read_package_file(Path::new("package.json"))?;
        let manifest: Value = serde_json::from_str(&package).map_err(error)?;
        if manifest.get("workspaces").is_some() {
            return Err(error(
                "npm workspaces are unsupported; expected a single package",
            ));
        }
        if ctx.package_file_exists(Path::new("npm-shrinkwrap.json")) {
            return Err(error(
                "npm-shrinkwrap.json is unsupported; use package-lock.json",
            ));
        }
        let install_npmrc = if ctx.package_file_exists(Path::new(".npmrc")) {
            install_npmrc(&ctx.read_package_file(Path::new(".npmrc"))?)?
        } else {
            None
        };
        let declared_scripts = ctx.attrs().dict_opt("scripts")?;
        let (target_srcs, any_scoped) = scripts::validate_scoping_attrs(ctx, declared_scripts)?;
        if let Some(scripts) = declared_scripts {
            for name in scripts.keys() {
                if manifest["scripts"][name]
                    .as_str()
                    .is_none_or(|s| s.trim().is_empty())
                {
                    return Err(error(format!("missing script {name:?} in package.json")));
                }
            }
        }
        let label = ctx.label();
        let node = resolve_toolchain(ctx, "node", &["npm", "node"])?;
        let runtime = resolve_base_runtime(ctx)?;

        let shared_modules = if ctx.attrs().get("node_modules").is_some() {
            Some(resolve_shared_node_modules(
                ctx,
                ctx.attrs().label("node_modules")?,
            )?)
        } else {
            None
        };
        let has_own_lockfile = shared_modules.is_none();

        let mut actions = Vec::new();
        let mut lock_digest_for_warm: Option<Digest> = None;
        let (install_id, install_output) = if let Some(shared) = shared_modules {
            // When sharing `node_modules` with a sibling target in the same package,
            // hash the local regular `package-lock.json` so warm build sandboxes
            // automatically shard on lockfile changes (and get fresh node_modules
            // symlinks whenever dependencies change). Cross-package shared modules
            // without a local lockfile stay cold/stateless.
            let lock = Path::new("package-lock.json");
            let regular = if ctx.attrs().get("src").is_some() {
                ctx.package_file_exists(lock)
            } else {
                let path = ctx.workspace_root().join(label.package()).join(lock);
                match std::fs::symlink_metadata(path) {
                    Ok(meta) => meta.is_file(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        ctx.record_absent_path(lock);
                        false
                    }
                    Err(_) => false,
                }
            };
            if regular {
                if let Ok(text) = ctx.read_package_file(lock) {
                    lock_digest_for_warm = Some(Digest::of(text.as_bytes()));
                }
            }
            shared
        } else {
            let lock = ctx.read_package_file(Path::new("package-lock.json"))?;
            lock_digest_for_warm = Some(Digest::of(lock.as_bytes()));
            let (private_lock, archives) = local_lock(&lock)?;
            if let Some(same_pkg) = find_same_package_node_modules(ctx) {
                same_pkg
            } else {
                let package_digest = ctx.put_bytes(package.as_bytes())?;
                let lock_digest = ctx.put_bytes(&private_lock)?;
                let install_id = if ctx.attrs().get("src").is_some() {
                    format!("npm_workspace install external {label}")
                } else {
                    format!("npm_workspace install {label}")
                };
                let mut install = with_env(
                    Action::builder(
                        install_id.clone(),
                        [
                            "sh",
                            "-ec",
                            r#"node "$(command -v npm)" ci --offline --ignore-scripts --no-audit --no-fund
mkdir -p node_modules
node -e "$1""#,
                            "npm-install",
                            FIX_NODE_BINS,
                        ],
                    ),
                    &node,
                    &runtime,
                )
                .source_input("package.json", "package.json", package_digest)
                .source_input("package-lock.json", "package-lock.json", lock_digest);
                if let Some(npmrc) = &install_npmrc {
                    let digest = ctx.put_bytes(npmrc.as_bytes())?;
                    install = install.source_input(".npmrc", ".npmrc", digest);
                }
                for (path, archive) in archives {
                    let id = format!(
                        "npm_workspace fetch {label} {} {}",
                        archive.key, archive.url
                    );
                    actions.push(
                        Action::builder(id.clone(), Vec::<String>::new())
                            .output("tgz", format!(".anneal/fetch/npm-{}.tgz", archive.key))
                            .platform_independent()
                            .fetch_sha512(archive.url, archive.digest)
                            .try_build()?,
                    );
                    install =
                        install.dependency_input(format!("npm:{}", archive.key), path, id, "tgz");
                }
                actions.push(
                    install
                        .configured(ctx.config().clone(), [])
                        .output_tree("node_modules", "node_modules")
                        .local_extraction()
                        .try_build()?,
                );
                (install_id, "node_modules".to_owned())
            }
        };

        let has_build_script = declared_scripts.is_some_and(|scripts| {
            scripts.values().any(|spec| {
                spec.as_dict()
                    .and_then(|t| t.get("kind"))
                    .and_then(crate::attrs::AttrValue::as_str)
                    == Some("build")
            })
        });
        let mut analysis = if any_scoped || has_build_script {
            scripts::npm_script_actions(
                ctx,
                &node,
                &runtime,
                &install_id,
                &install_output,
                has_own_lockfile,
                any_scoped,
                target_srcs,
                lock_digest_for_warm,
                actions,
            )?
        } else {
            script_actions(
                ctx,
                "npm",
                &node,
                &runtime,
                NodeModules::Tree {
                    action: &install_id,
                    output: &install_output,
                },
                actions,
            )?
        };
        analysis.providers.groups.insert(
            "env".into(),
            FileSet {
                files: vec![Artifact {
                    path: PathBuf::from("node_modules"),
                    source: ArtifactSource::Output {
                        action: install_id,
                        name: install_output,
                    },
                    kind: ArtifactKind::Tree,
                }],
            },
        );
        Ok(analysis)
    }
}

fn resolve_shared_node_modules(
    ctx: &RuleContext,
    nm_label: &Label,
) -> Result<(String, String), RuleError> {
    let dep = ctx
        .deps()
        .iter()
        .find(|d| &d.label == nm_label)
        .ok_or_else(|| {
            error(format!(
                "`node_modules` dependency {nm_label} was not resolved"
            ))
        })?;
    let files = dep
        .providers
        .groups
        .get("env")
        .or(dep.providers.files.as_ref())
        .map(|fs| fs.files.as_slice())
        .unwrap_or(&[]);
    match files {
        [art] if art.kind == ArtifactKind::Tree => match &art.source {
            ArtifactSource::Output { action, name }
                if action.starts_with("npm_workspace install ") && name == "node_modules" =>
            {
                Ok((action.clone(), name.clone()))
            }
            ArtifactSource::Output { .. } | ArtifactSource::Source(_) => Err(error(format!(
                "`node_modules` dependency {nm_label} must expose a single npm_workspace installation tree (e.g. an npm_workspace target or its `[env]` group)"
            ))),
        },
        _ => Err(error(format!(
            "`node_modules` dependency {nm_label} must expose a single npm_workspace installation tree (e.g. an npm_workspace target or its `[env]` group)"
        ))),
    }
}

/// If this target already depends on a sibling `npm_workspace` in the same
/// package whose installation came from this package's `package.json` and
/// `package-lock.json`, reuse its immutable `node_modules` tree directly.
fn find_same_package_node_modules(ctx: &RuleContext) -> Option<(String, String)> {
    // A local BUILD package may wrap several unrelated upstream lockfiles.
    if ctx.attrs().get("src").is_some() {
        return None;
    }
    let pkg = ctx.label().package();
    let prefix = format!("npm_workspace install //{pkg}:");
    for dep in ctx.deps() {
        if dep.label.package() != pkg {
            continue;
        }
        let Some(files) = dep
            .providers
            .groups
            .get("env")
            .map(|fs| fs.files.as_slice())
        else {
            continue;
        };
        if let [art] = files {
            if art.kind == ArtifactKind::Tree {
                if let ArtifactSource::Output { action, name } = &art.source {
                    if name == "node_modules" && action.starts_with(&prefix) {
                        return Some((action.clone(), name.clone()));
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn locked() -> Value {
        json!({"lockfileVersion":3,"packages":{"":{},"node_modules/a":{
            "resolved":"https://registry.npmjs.org/a/-/a-1.tgz",
            "integrity":"sha512-Eht5w30ruCXgFmxVUSlNWQ9iiimq07URKeFS3hNc8cUWy1llX4KDWfyEDZRycMc+znsN9Ux5/tJ/BFdgdOwA3A=="
        }}})
    }

    #[test]
    fn only_private_install_lock_uses_deduplicated_local_urls() {
        for version in [2, 3] {
            let mut source = locked();
            source["lockfileVersion"] = json!(version);
            source["packages"]["node_modules/b/node_modules/a"] =
                source["packages"]["node_modules/a"].clone();
            if version == 2 {
                source["dependencies"] = json!({"a":{"resolved":"https://example.org"}});
            }
            let (bytes, archives) = local_lock(&source.to_string()).unwrap();
            assert_eq!(archives.len(), 1);
            let lock: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(lock.get("dependencies").is_none());
            for path in ["node_modules/a", "node_modules/b/node_modules/a"] {
                assert_eq!(
                    lock["packages"][path]["resolved"],
                    format!("file:{}", archives.keys().next().unwrap())
                );
            }
        }
    }

    #[test]
    fn rejects_unpinned_or_unsupported_packages() {
        for (field, bad) in [
            ("resolved", json!("file:../a.tgz")),
            ("resolved", json!("https://registry.npmjs.org.evil/a.tgz")),
            ("integrity", Value::Null),
            ("integrity", json!("sha512-not-a-pin")),
            ("link", json!(true)),
            ("inBundle", json!(true)),
        ] {
            let mut source = locked();
            source["packages"]["node_modules/a"][field] = bad;
            assert!(local_lock(&source.to_string()).is_err());
        }
        for bad in [
            json!({}),
            json!({"lockfileVersion":1,"packages":{"":{}}}),
            json!({"lockfileVersion":3,"packages":{"":{"workspaces":["a"]}}}),
        ] {
            assert!(local_lock(&bad.to_string()).is_err());
        }
    }

    #[test]
    fn npmrc_keeps_install_settings_and_refuses_unknown_or_literal_secrets() {
        let rc = "; comment\nregistry=https://registry.npmjs.org/\n\
                  @acme:registry=https://npm.example/\n\
                  //registry.npmjs.org/:_authToken=${NPM_TOKEN}\n\
                  save-exact=true\nengine-strict=true\n legacy-peer-deps = true \n\
                  init-author-name=x\nfund=false\n";
        assert_eq!(
            install_npmrc(rc).unwrap().as_deref(),
            Some("engine-strict=true\nlegacy-peer-deps=true\n")
        );
        assert_eq!(install_npmrc("save-exact=true\n# x\n").unwrap(), None);
        for (bad, why) in [
            ("//registry.npmjs.org/:_authToken=npm_abc123\n", "literal"),
            ("_auth=dXNlcjpwYXNz\n", "literal"),
            ("script-shell=bash\n", "unsupported"),
            ("node-linker=hoisted\n", "unsupported"),
            ("omit=${OMIT}\n", "environment"),
            ("[section]\n", "section"),
        ] {
            let err = install_npmrc(bad).unwrap_err().to_string();
            assert!(err.contains(why), "{bad}: {err}");
        }
    }

    mod scoped_inputs_tests {
        use super::*;
        use crate::attrs::{AttrValue, Attrs};
        use crate::context::{ResolvedDep, TestContext};
        use crate::providers::ProviderSet;
        use anneal_cas::Cas;
        use anneal_core::{AxisValues, Configuration, Platform};
        use std::collections::BTreeSet;
        use std::fs;

        fn cfg() -> Configuration {
            Configuration::new(Platform::new("host", "host"), AxisValues::default())
        }

        fn empty_lock() -> Value {
            json!({"lockfileVersion": 3, "packages": {"": {}}})
        }

        fn seed_pkg(dir: &Path) {
            crate::toolchain::seed_analysis_tools(dir.parent().unwrap());
            fs::create_dir_all(dir.join("src/components")).unwrap();
            fs::write(
                dir.join("package.json"),
                json!({
                    "name": "frontend",
                    "private": true,
                    "scripts": {
                        "generate-client": "node gen.mjs",
                        "typecheck": "node check.mjs",
                        "test": "node test.mjs"
                    }
                })
                .to_string(),
            )
            .unwrap();
            fs::write(dir.join("package-lock.json"), empty_lock().to_string()).unwrap();
            fs::write(dir.join("openapi-ts.config.ts"), "export default {};\n").unwrap();
            fs::write(dir.join("gen.mjs"), "console.log('gen');\n").unwrap();
            fs::write(
                dir.join("src/components/App.tsx"),
                "export const App = () => null;\n",
            )
            .unwrap();
        }

        fn build_script_spec(out_dir: &str, inputs: Option<Vec<&str>>) -> AttrValue {
            let mut m = BTreeMap::new();
            m.insert("kind".into(), AttrValue::String("build".into()));
            m.insert(
                "output_dirs".into(),
                AttrValue::StringList(vec![out_dir.into()]),
            );
            m.insert("deterministic".into(), AttrValue::Bool(true));
            if let Some(list) = inputs {
                m.insert(
                    "inputs".into(),
                    AttrValue::StringList(list.into_iter().map(str::to_owned).collect()),
                );
            }
            AttrValue::Dict(m)
        }

        fn typecheck_script_spec() -> AttrValue {
            let mut m = BTreeMap::new();
            m.insert("kind".into(), AttrValue::String("build".into()));
            m.insert("deterministic".into(), AttrValue::Bool(true));
            AttrValue::Dict(m)
        }

        fn input_paths(action: &Action) -> BTreeSet<PathBuf> {
            action.inputs().values().map(|i| i.path.clone()).collect()
        }

        fn action_key(action: &Action) -> Digest {
            anneal_action::action_digest(action)
        }

        #[test]
        fn target_srcs_limits_inputs_and_ignores_unrelated_ui_edits() {
            let tmp = tempfile::tempdir().unwrap();
            let pkg = tmp.path().join("frontend");
            seed_pkg(&pkg);
            let cas = Cas::open(tmp.path().join("cas")).unwrap();
            let label = Label::parse("//frontend:client").unwrap();

            let mut scripts = BTreeMap::new();
            scripts.insert(
                "generate-client".into(),
                build_script_spec("src/client", None),
            );
            let attrs = Attrs::builder()
                .value(
                    "srcs",
                    AttrValue::StringList(vec!["openapi-ts.config.ts".into(), "gen.mjs".into()]),
                )
                .value("scripts", AttrValue::Dict(scripts))
                .build();

            let config = cfg();
            let tc1 = TestContext::new().host_toolchains(true);
            let ctx1 = tc1.context(label.clone(), &attrs, &config, &pkg, &cas, &[]);
            let a1 = NpmWorkspace.analyze(&ctx1).unwrap();
            let gen1 = a1
                .actions
                .iter()
                .find(|a| a.name() == "npm_workspace build //frontend:client generate-client")
                .unwrap();

            assert_eq!(
                input_paths(gen1),
                BTreeSet::from([
                    PathBuf::from("package.json"),
                    PathBuf::from("package-lock.json"),
                    PathBuf::from("openapi-ts.config.ts"),
                    PathBuf::from("gen.mjs"),
                    PathBuf::from("node_modules"),
                ])
            );
            // Unrelated UI file was neither staged nor recorded as a source path.
            assert!(!tc1
                .source_paths()
                .paths()
                .contains(Path::new("frontend/src/components/App.tsx")));

            // Editing an unrelated UI file keeps the exact same action identity.
            fs::write(
                pkg.join("src/components/App.tsx"),
                "export const App = () => 'changed';\n",
            )
            .unwrap();
            let tc2 = TestContext::new().host_toolchains(true);
            let ctx2 = tc2.context(label.clone(), &attrs, &config, &pkg, &cas, &[]);
            let a2 = NpmWorkspace.analyze(&ctx2).unwrap();
            let gen2 = a2
                .actions
                .iter()
                .find(|a| a.name() == "npm_workspace build //frontend:client generate-client")
                .unwrap();
            assert_eq!(action_key(gen1), action_key(gen2));

            // Editing a declared input changes the action identity.
            fs::write(
                pkg.join("openapi-ts.config.ts"),
                "export default { v: 2 };\n",
            )
            .unwrap();
            let tc3 = TestContext::new().host_toolchains(true);
            let ctx3 = tc3.context(label, &attrs, &config, &pkg, &cas, &[]);
            let a3 = NpmWorkspace.analyze(&ctx3).unwrap();
            let gen3 = a3
                .actions
                .iter()
                .find(|a| a.name() == "npm_workspace build //frontend:client generate-client")
                .unwrap();
            assert_ne!(action_key(gen1), action_key(gen3));
        }

        #[test]
        fn per_script_inputs_allows_mixed_scoped_and_unscoped_without_implicit_narrowing() {
            let tmp = tempfile::tempdir().unwrap();
            let pkg = tmp.path().join("frontend");
            seed_pkg(&pkg);
            let cas = Cas::open(tmp.path().join("cas")).unwrap();
            let label = Label::parse("//frontend:web").unwrap();

            let mut scripts = BTreeMap::new();
            scripts.insert(
                "generate-client".into(),
                build_script_spec("src/client", Some(vec!["openapi-ts.config.ts"])),
            );
            scripts.insert("typecheck".into(), typecheck_script_spec());
            let attrs = Attrs::builder()
                .value("scripts", AttrValue::Dict(scripts))
                .build();

            let config = cfg();
            let tc = TestContext::new().host_toolchains(true);
            let ctx = tc.context(label, &attrs, &config, &pkg, &cas, &[]);
            let analysis = NpmWorkspace.analyze(&ctx).unwrap();

            let gen = analysis
                .actions
                .iter()
                .find(|a| a.name() == "npm_workspace build //frontend:web generate-client")
                .unwrap();
            let tc_act = analysis
                .actions
                .iter()
                .find(|a| a.name() == "npm_workspace build //frontend:web typecheck")
                .unwrap();

            assert!(!input_paths(gen).contains(Path::new("src/components/App.tsx")));
            assert!(input_paths(gen).contains(Path::new("openapi-ts.config.ts")));
            // Sibling without `inputs` still sweeps the full package (no implicit narrowing).
            assert!(input_paths(tc_act).contains(Path::new("src/components/App.tsx")));
        }

        #[test]
        fn empty_srcs_and_explicit_package_json_and_lockfile_deletion_behave_soundly() {
            let tmp = tempfile::tempdir().unwrap();
            let pkg = tmp.path().join("frontend");
            seed_pkg(&pkg);
            let cas = Cas::open(tmp.path().join("cas")).unwrap();

            let env_label = Label::parse("//frontend:env[env]").unwrap();
            let env_dep = ResolvedDep {
                label: env_label.clone(),
                providers: ProviderSet {
                    files: Some(FileSet {
                        files: vec![Artifact {
                            path: PathBuf::from("node_modules"),
                            source: ArtifactSource::Output {
                                action: "npm_workspace install //frontend:env".into(),
                                name: "node_modules".into(),
                            },
                            kind: ArtifactKind::Tree,
                        }],
                    }),
                    ..Default::default()
                },
            };

            let mut scripts = BTreeMap::new();
            scripts.insert(
                "generate-client".into(),
                build_script_spec("src/client", None),
            );
            // Empty `srcs = []` stages only manifests + node_modules.
            let attrs = Attrs::builder()
                .value("node_modules", AttrValue::Label(env_label))
                .value("srcs", AttrValue::StringList(vec![]))
                .value("scripts", AttrValue::Dict(scripts))
                .build();

            let config = cfg();
            let deps1 = [env_dep.clone()];
            let label = Label::parse("//frontend:client").unwrap();
            let tc1 = TestContext::new().host_toolchains(true);
            let ctx1 = tc1.context(label.clone(), &attrs, &config, &pkg, &cas, &deps1);
            let a1 = NpmWorkspace.analyze(&ctx1).unwrap();
            let gen1 = a1
                .actions
                .iter()
                .find(|a| a.name() == "npm_workspace build //frontend:client generate-client")
                .unwrap();
            assert_eq!(
                input_paths(gen1),
                BTreeSet::from([
                    PathBuf::from("package.json"),
                    PathBuf::from("package-lock.json"),
                    PathBuf::from("node_modules"),
                ])
            );

            // Deleting package-lock.json under shared node_modules changes the action identity.
            fs::remove_file(pkg.join("package-lock.json")).unwrap();
            let deps2 = [env_dep];
            let tc2 = TestContext::new().host_toolchains(true);
            let ctx2 = tc2.context(label, &attrs, &config, &pkg, &cas, &deps2);
            let a2 = NpmWorkspace.analyze(&ctx2).unwrap();
            let gen2 = a2
                .actions
                .iter()
                .find(|a| a.name() == "npm_workspace build //frontend:client generate-client")
                .unwrap();
            assert_eq!(
                input_paths(gen2),
                BTreeSet::from([PathBuf::from("package.json"), PathBuf::from("node_modules"),])
            );
            assert_ne!(action_key(gen1), action_key(gen2));
        }

        #[test]
        fn explicit_package_json_in_srcs_is_deduplicated_and_exec_bit_changes_key() {
            let tmp = tempfile::tempdir().unwrap();
            let pkg = tmp.path().join("frontend");
            seed_pkg(&pkg);
            let cas = Cas::open(tmp.path().join("cas")).unwrap();
            let label = Label::parse("//frontend:client").unwrap();

            let mut scripts = BTreeMap::new();
            scripts.insert(
                "generate-client".into(),
                build_script_spec("src/client", None),
            );
            let attrs = Attrs::builder()
                .value(
                    "srcs",
                    AttrValue::StringList(vec!["package.json".into(), "gen.mjs".into()]),
                )
                .value("scripts", AttrValue::Dict(scripts))
                .build();

            let config = cfg();
            let tc1 = TestContext::new().host_toolchains(true);
            let ctx1 = tc1.context(label.clone(), &attrs, &config, &pkg, &cas, &[]);
            let a1 = NpmWorkspace.analyze(&ctx1).unwrap();
            let gen1 = a1
                .actions
                .iter()
                .find(|a| a.name() == "npm_workspace build //frontend:client generate-client")
                .unwrap();

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = fs::metadata(pkg.join("gen.mjs")).unwrap().permissions();
                perms.set_mode(0o755);
                fs::set_permissions(pkg.join("gen.mjs"), perms).unwrap();

                let tc2 = TestContext::new().host_toolchains(true);
                let ctx2 = tc2.context(label, &attrs, &config, &pkg, &cas, &[]);
                let a2 = NpmWorkspace.analyze(&ctx2).unwrap();
                let gen2 = a2
                    .actions
                    .iter()
                    .find(|a| a.name() == "npm_workspace build //frontend:client generate-client")
                    .unwrap();
                assert_eq!(gen2.inputs()["gen.mjs"].kind, ArtifactKind::Executable);
                assert_ne!(action_key(gen1), action_key(gen2));
            }
        }

        #[test]
        fn rejects_unsafe_and_ambiguous_scoped_input_declarations() {
            let tmp = tempfile::tempdir().unwrap();
            let pkg = tmp.path().join("frontend");
            seed_pkg(&pkg);
            fs::create_dir_all(pkg.join("nested")).unwrap();
            fs::write(pkg.join("nested/anneal.toml"), "[toolchains]\n").unwrap();
            fs::write(pkg.join("nested/inside.ts"), "export {};\n").unwrap();
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(pkg.join("openapi-ts.config.ts"), pkg.join("link.ts"))
                    .unwrap();
                std::os::unix::fs::symlink(pkg.join("src"), pkg.join("link_dir")).unwrap();
            }

            let config = cfg();
            let cas = Cas::open(tmp.path().join("cas")).unwrap();
            let label = Label::parse("//frontend:client").unwrap();

            let bad_paths = [
                "",
                ".",
                "./gen.mjs",
                "../outside.ts",
                "src/../gen.mjs",
                "/etc/passwd",
                "src/",
                "src//gen.mjs",
                "src\\gen.mjs",
                "*.ts",
                "src/?.ts",
                "node_modules/foo/index.js",
                ".git/config",
                ".anneal/state",
                ".anneal-npm/x.tgz",
                ".anneal-services/env",
                "missing.ts",
                "src",
                "nested/inside.ts",
                #[cfg(unix)]
                "link.ts",
                #[cfg(unix)]
                "link_dir/components/App.tsx",
            ];

            for bad in bad_paths {
                let mut scripts = BTreeMap::new();
                scripts.insert(
                    "generate-client".into(),
                    build_script_spec("src/client", None),
                );
                let attrs = Attrs::builder()
                    .value("srcs", AttrValue::StringList(vec![bad.into()]))
                    .value("scripts", AttrValue::Dict(scripts))
                    .build();
                let tc = TestContext::new().host_toolchains(true);
                let ctx = tc.context(label.clone(), &attrs, &config, &pkg, &cas, &[]);
                assert!(
                    NpmWorkspace.analyze(&ctx).is_err(),
                    "expected unsafe path {bad:?} to fail analysis"
                );
            }

            // Duplicate entry in `srcs`.
            {
                let mut scripts = BTreeMap::new();
                scripts.insert(
                    "generate-client".into(),
                    build_script_spec("src/client", None),
                );
                let attrs = Attrs::builder()
                    .value(
                        "srcs",
                        AttrValue::StringList(vec!["gen.mjs".into(), "gen.mjs".into()]),
                    )
                    .value("scripts", AttrValue::Dict(scripts))
                    .build();
                let tc = TestContext::new().host_toolchains(true);
                let ctx = tc.context(label.clone(), &attrs, &config, &pkg, &cas, &[]);
                let err = NpmWorkspace.analyze(&ctx).unwrap_err().to_string();
                assert!(err.contains("duplicate path"), "{err}");
            }

            // Combining target `srcs` with script `inputs`.
            {
                let mut scripts = BTreeMap::new();
                scripts.insert(
                    "generate-client".into(),
                    build_script_spec("src/client", Some(vec!["gen.mjs"])),
                );
                let attrs = Attrs::builder()
                    .value("srcs", AttrValue::StringList(vec!["gen.mjs".into()]))
                    .value("scripts", AttrValue::Dict(scripts))
                    .build();
                let tc = TestContext::new().host_toolchains(true);
                let ctx = tc.context(label.clone(), &attrs, &config, &pkg, &cas, &[]);
                let err = NpmWorkspace.analyze(&ctx).unwrap_err().to_string();
                assert!(err.contains("cannot combine"), "{err}");
            }

            // `srcs` on install-only target (no scripts).
            {
                let attrs = Attrs::builder()
                    .value("srcs", AttrValue::StringList(vec!["gen.mjs".into()]))
                    .build();
                let tc = TestContext::new().host_toolchains(true);
                let ctx = tc.context(label.clone(), &attrs, &config, &pkg, &cas, &[]);
                let err = NpmWorkspace.analyze(&ctx).unwrap_err().to_string();
                assert!(
                    err.contains("requires at least one declared script"),
                    "{err}"
                );
            }

            // Unknown script key typo (`input` instead of `inputs`).
            {
                let mut spec = BTreeMap::new();
                spec.insert("kind".into(), AttrValue::String("build".into()));
                spec.insert(
                    "output_dirs".into(),
                    AttrValue::StringList(vec!["src/client".into()]),
                );
                spec.insert(
                    "input".into(),
                    AttrValue::StringList(vec!["gen.mjs".into()]),
                );
                let mut scripts = BTreeMap::new();
                scripts.insert("generate-client".into(), AttrValue::Dict(spec));
                let attrs = Attrs::builder()
                    .value("scripts", AttrValue::Dict(scripts))
                    .build();
                let tc = TestContext::new().host_toolchains(true);
                let ctx = tc.context(label.clone(), &attrs, &config, &pkg, &cas, &[]);
                let err = NpmWorkspace.analyze(&ctx).unwrap_err().to_string();
                assert!(err.contains("unknown field"), "{err}");
            }

            // Declared output overlapping declared input.
            {
                let mut scripts = BTreeMap::new();
                scripts.insert("generate-client".into(), build_script_spec("src", None));
                let attrs = Attrs::builder()
                    .value(
                        "srcs",
                        AttrValue::StringList(vec!["src/components/App.tsx".into()]),
                    )
                    .value("scripts", AttrValue::Dict(scripts))
                    .build();
                let tc = TestContext::new().host_toolchains(true);
                let ctx = tc.context(label.clone(), &attrs, &config, &pkg, &cas, &[]);
                let err = NpmWorkspace.analyze(&ctx).unwrap_err().to_string();
                assert!(err.contains("overlaps input"), "{err}");
            }

            // Routed `data` colliding with declared input.
            {
                let api_label = Label::parse("//backend:openapi").unwrap();
                let api_dep = ResolvedDep {
                    label: api_label.clone(),
                    providers: ProviderSet {
                        files: Some(FileSet {
                            files: vec![Artifact {
                                path: PathBuf::from("openapi.json"),
                                source: ArtifactSource::Output {
                                    action: "genrule //backend:openapi".into(),
                                    name: "openapi.json".into(),
                                },
                                kind: ArtifactKind::File,
                            }],
                        }),
                        ..Default::default()
                    },
                };
                let mut scripts = BTreeMap::new();
                scripts.insert(
                    "generate-client".into(),
                    build_script_spec("src/client", None),
                );
                let attrs = Attrs::builder()
                    .value("srcs", AttrValue::StringList(vec!["gen.mjs".into()]))
                    .value(
                        "data",
                        AttrValue::LabelKeyedStringDict(vec![(api_label, "gen.mjs".into())]),
                    )
                    .value("scripts", AttrValue::Dict(scripts))
                    .build();
                let deps = [api_dep];
                let tc = TestContext::new().host_toolchains(true);
                let ctx = tc.context(label, &attrs, &config, &pkg, &cas, &deps);
                let err = NpmWorkspace.analyze(&ctx).unwrap_err().to_string();
                assert!(err.contains("collides with routed `data`"), "{err}");
            }
        }

        #[test]
        fn incremental_build_scripts_attach_lock_sharded_warm_state_with_hermetic_digest_parity() {
            let tmp = tempfile::tempdir().unwrap();
            let pkg = tmp.path().join("frontend");
            seed_pkg(&pkg);
            let cas = Cas::open(tmp.path().join("cas")).unwrap();
            let label = Label::parse("//frontend:app").unwrap();

            let mut test_spec = BTreeMap::new();
            test_spec.insert("kind".into(), AttrValue::String("test".into()));
            let mut scripts = BTreeMap::new();
            scripts.insert("typecheck".into(), typecheck_script_spec());
            scripts.insert("test".into(), AttrValue::Dict(test_spec));
            let attrs = Attrs::builder()
                .value("scripts", AttrValue::Dict(scripts))
                .build();

            let herm_axes = AxisValues {
                exec_mode: anneal_core::ExecMode::Hermetic,
                ..Default::default()
            };
            let herm_cfg = Configuration::new(Platform::new("host", "host"), herm_axes);

            let inc_axes = AxisValues {
                exec_mode: anneal_core::ExecMode::Incremental,
                ..Default::default()
            };
            let inc_cfg = Configuration::new(Platform::new("host", "host"), inc_axes);

            let tc_h = TestContext::new().host_toolchains(true);
            let a_h = NpmWorkspace
                .analyze(&tc_h.context(label.clone(), &attrs, &herm_cfg, &pkg, &cas, &[]))
                .unwrap();
            let tc_i1 = TestContext::new().host_toolchains(true);
            let a_i1 = NpmWorkspace
                .analyze(&tc_i1.context(label.clone(), &attrs, &inc_cfg, &pkg, &cas, &[]))
                .unwrap();

            let check_h = a_h
                .actions
                .iter()
                .find(|a| a.name() == "npm_workspace build //frontend:app typecheck")
                .unwrap();
            let check_i1 = a_i1
                .actions
                .iter()
                .find(|a| a.name() == "npm_workspace build //frontend:app typecheck")
                .unwrap();
            let test_i1 = a_i1
                .actions
                .iter()
                .find(|a| a.name() == "npm_workspace test //frontend:app test")
                .unwrap();

            // Hermetic has no warm state; incremental build attaches Mutate state; test stays stateless.
            assert!(check_h.state_owner().is_none());
            let owner1 = check_i1
                .state_owner()
                .expect("incremental build script should attach warm state");
            assert_eq!(owner1.access, anneal_action::StateAccess::Mutate);
            // No state paths: the executor keeps only staged inputs between
            // runs, so the runner needs no write ledger of its own.
            assert!(owner1.paths.is_empty());
            assert_eq!(check_h.command(), check_i1.command());
            assert!(test_i1.state_owner().is_none());

            // Action digest matches between Hermetic and Incremental so Incremental hits Hermetic cache entries.
            assert_eq!(action_key(check_h), action_key(check_i1));

            // Changing package-lock.json must change the warm state shard key (forcing a fresh warm dir).
            let mut lock2 = empty_lock();
            lock2["name"] = json!("frontend-updated");
            fs::write(pkg.join("package-lock.json"), lock2.to_string()).unwrap();
            let tc_i2 = TestContext::new().host_toolchains(true);
            let a_i2 = NpmWorkspace
                .analyze(&tc_i2.context(label, &attrs, &inc_cfg, &pkg, &cas, &[]))
                .unwrap();
            let check_i2 = a_i2
                .actions
                .iter()
                .find(|a| a.name() == "npm_workspace build //frontend:app typecheck")
                .unwrap();
            let owner2 = check_i2.state_owner().unwrap();
            assert_ne!(owner1.key, owner2.key);

            // Scoped build generators (`srcs = [...]`) stay stateless so they do not
            // duplicate persistent `node_modules` warm directories on disk.
            let mut gen_scripts = BTreeMap::new();
            gen_scripts.insert(
                "generate-client".into(),
                build_script_spec("src/client", None),
            );
            let scoped_attrs = Attrs::builder()
                .value("srcs", AttrValue::StringList(vec!["gen.mjs".into()]))
                .value("scripts", AttrValue::Dict(gen_scripts))
                .build();
            let tc_scoped = TestContext::new().host_toolchains(true);
            let a_scoped = NpmWorkspace
                .analyze(&tc_scoped.context(
                    Label::parse("//frontend:client").unwrap(),
                    &scoped_attrs,
                    &inc_cfg,
                    &pkg,
                    &cas,
                    &[],
                ))
                .unwrap();
            let gen_scoped = a_scoped
                .actions
                .iter()
                .find(|a| a.name() == "npm_workspace build //frontend:client generate-client")
                .unwrap();
            assert!(gen_scoped.state_owner().is_none());
        }
    }
}
