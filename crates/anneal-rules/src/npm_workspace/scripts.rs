//! Scoped script action construction and input validation for `npm_workspace`.
//!
//! When a target declares `srcs` or a script declares `scripts[name].inputs`,
//! each scoped script stages — and hashes into its action identity — **only**:
//! - `package.json`
//! - `package-lock.json` (when present in the package)
//! - the explicitly listed package-relative regular files
//! - the immutable locked `node_modules` tree (`[env]`)
//! - any routed `data` inputs
//!
//! Unscoped sibling scripts (when `srcs` is omitted and a script omits `inputs`)
//! retain the default whole-package sweep (`ctx.script_sources`) with no
//! implicit narrowing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anneal_action::{Action, ActionBuilder, ArtifactKind, CachePolicy, InputSource, Toolchain};
use anneal_core::{Digest, ExecMode};

use crate::attrs::AttrValue;
use crate::context::RuleContext;
use crate::providers::{
    resolve_routed_deps, route_data_inputs, Artifact, ArtifactSource, FileSet, ProviderSet,
};
use crate::rule::{Analysis, RuleError};
use crate::state::{Attestation, Concurrency, PersistentStateDecl, StateActionExt, StateKind};

use super::{error, with_env};

/// Revocation epoch for warm `npm_workspace` build sandboxes (DESIGN.md §2.6).
/// Epoch 2 dropped the `.anneal-npm-warm/created.json` ledger: the executor now
/// keeps only staged inputs between runs. Epoch-1 trees are revoked.
const NPM_WARM_EPOCH: u32 = 2;

/// Directories skipped when an unscoped script sweeps the package.
const IGNORED_DIRS: &[&str] = &[
    "node_modules",
    ".pnpm-store",
    ".anneal-pnpm-seed",
    ".anneal-npm",
    ".git",
    ".anneal",
];

/// Single-process Node wrapper for `npm_workspace` build scripts.
///
/// Identical in `Hermetic` and `Incremental` modes so `Incremental` runs still
/// hit `Hermetic` cache entries (`ActionIdentity` excludes `StateAccess::Mutate`).
///
/// It keeps no record between runs. A warm build declares no state paths, so
/// the executor discards everything except staged inputs before reusing the
/// tree, and never reuses a failed or interrupted run. The runner only removes
/// new top-level `node_modules` entries (`.cache`, `.vite`, …) that tools
/// write: the executor's layout check would otherwise rebuild the private
/// `node_modules` cold. Removal never follows links. Anything it misses, or
/// anything deeper in `node_modules`, still fails that check and runs cold.
const NPM_BUILD_RUNNER: &str = r##"
const fs = require('node:fs');
const path = require('node:path');
const cp = require('node:child_process');

const [shBin, npmBin, scriptName, stampPath] = process.argv.slice(1);
const lstat = (p) => { try { return fs.lstatSync(p); } catch { return null; } };
const modules = () => (lstat('node_modules')?.isDirectory() ? fs.readdirSync('node_modules') : []);

function remove(p) {
  const st = lstat(p);
  if (!st) return;
  if (!st.isDirectory()) return fs.unlinkSync(p);
  fs.chmodSync(p, 0o700);
  for (const name of fs.readdirSync(p)) remove(path.join(p, name));
  fs.rmdirSync(p);
}

const installed = new Set(modules());
const res = cp.spawnSync(process.execPath, [npmBin, 'run', scriptName], {
  stdio: 'inherit',
  env: { ...process.env, npm_config_script_shell: shBin },
});
for (const name of modules()) {
  if (!installed.has(name)) {
    try { remove(path.join('node_modules', name)); } catch {}
  }
}
if (res.error) throw res.error;
if (res.signal) {
  process.kill(process.pid, res.signal);
  process.exit(128);
}
if (res.status !== 0) process.exit(res.status ?? 1);

if (stampPath) {
  const dir = path.dirname(stampPath);
  if (lstat(dir) && !lstat(dir).isDirectory()) fs.unlinkSync(dir);
  fs.mkdirSync(dir, { recursive: true });
  if (lstat(stampPath)) remove(stampPath);
  fs.writeFileSync(stampPath, '', { flag: 'wx' });
}
"##;

/// Supported keys inside each `scripts[name]` table on `npm_workspace`.
const ALLOWED_SCRIPT_KEYS: &[&str] = &[
    "kind",
    "deterministic",
    "env",
    "services",
    "timeout_ms",
    "outputs",
    "output_dirs",
    "inputs",
];

/// Validate `srcs` and every `scripts[name]` entry up front so invalid or
/// ambiguous declarations fail loudly regardless of whether scoping is enabled.
/// Returns `true` when at least one script uses scoped inputs (either via
/// target-level `srcs` or per-script `inputs`).
pub(super) fn validate_scoping_attrs<'a>(
    ctx: &'a RuleContext<'a>,
    scripts: Option<&BTreeMap<String, AttrValue>>,
) -> Result<(Option<&'a [String]>, bool), RuleError> {
    let target_srcs = match ctx.attrs().get("srcs") {
        None => None,
        Some(_) => Some(ctx.attrs().string_list("srcs")?),
    };

    let Some(scripts) = scripts else {
        if target_srcs.is_some() {
            return Err(error(
                "`srcs` requires at least one declared script in `scripts`; \
                 install-only targets only read `package.json` and `package-lock.json`",
            ));
        }
        return Ok((None, false));
    };

    if target_srcs.is_some() && scripts.is_empty() {
        return Err(error(
            "`srcs` requires at least one declared script in `scripts`; \
             install-only targets only read `package.json` and `package-lock.json`",
        ));
    }

    let mut any_script_inputs = false;
    for (name, spec) in scripts {
        let Some(table) = spec.as_dict() else {
            return Err(error(format!("scripts[{name:?}] must be a table")));
        };
        for key in table.keys() {
            if !ALLOWED_SCRIPT_KEYS.contains(&key.as_str()) {
                return Err(error(format!(
                    "scripts[{name:?}] has unknown field {key:?}; supported fields are {}",
                    ALLOWED_SCRIPT_KEYS.join(", ")
                )));
            }
        }
        if let Some(inputs_val) = table.get("inputs") {
            if inputs_val.as_string_list().is_none() {
                return Err(error(format!(
                    "scripts[{name:?}].inputs must be a list of strings"
                )));
            }
            if target_srcs.is_some() {
                return Err(error(format!(
                    "cannot combine target-level `srcs` with `scripts[{name:?}].inputs`; \
                     declare scoped inputs at one level"
                )));
            }
            any_script_inputs = true;
        }
    }

    Ok((target_srcs, target_srcs.is_some() || any_script_inputs))
}

/// Build all `npm_workspace` script actions (both scoped and unscoped).
///
/// In `ExecMode::Incremental`, `kind = "build"` scripts with a package-local
/// lockfile digest attach a per-script `StateKind::Interleaved` warm sandbox
/// so verified read-only `node_modules` stay in place across edits instead of
/// re-materializing and deleting thousands of files on every edit. `ExecMode::Hermetic`
/// and all `kind = "test"` scripts remain stateless cold sandboxes.
#[allow(clippy::too_many_arguments)]
pub(super) fn npm_script_actions(
    ctx: &RuleContext,
    node: &Toolchain,
    runtime: &Toolchain,
    install_id: &str,
    install_output: &str,
    has_own_lockfile: bool,
    any_scoped: bool,
    target_srcs: Option<&[String]>,
    lock_digest_for_warm: Option<Digest>,
    mut actions: Vec<Action>,
) -> Result<Analysis, RuleError> {
    let label = ctx.label();
    let rule = "npm_workspace";
    let incremental = ctx.config().axes().exec_mode == ExecMode::Incremental;
    let target_env = ctx.attrs().string_map_opt("env")?;
    validate_npm_user_env(&target_env)?;

    let service_graph = crate::service::resolve_service_graph(ctx, "services", rule)?;
    let loopback = crate::service::test_loopback(ctx, rule)?;
    let service_supervisor = if service_graph.is_some() {
        Some(crate::service::prepare_supervisor(ctx)?)
    } else {
        None
    };

    let test_script_argv = |name: &str| {
        vec![
            "sh".to_owned(),
            "-ec".into(),
            r#"export npm_config_script_shell="$(command -v sh)"; node "$(command -v npm)" run "$1""#
                .to_owned(),
            "npm".into(),
            name.to_owned(),
        ]
    };
    let build_script_argv = |name: &str, stamp: Option<&String>| {
        let mut argv = vec![
            "sh".to_owned(),
            "-ec".into(),
            r#"exec node -e "$1" -- "$(command -v sh)" "$(command -v npm)" "$2" "${3:-}""#
                .to_owned(),
            "npm-build".into(),
            NPM_BUILD_RUNNER.to_owned(),
            name.to_owned(),
        ];
        argv.extend(stamp.cloned());
        argv
    };

    let mut provided: Vec<Artifact> = Vec::new();
    let mut groups: BTreeMap<String, FileSet> = BTreeMap::new();
    let mut any_service_test = false;

    if let Some(scripts) = ctx.attrs().dict_opt("scripts")? {
        let routed = if ctx.attrs().get("data").is_some() {
            resolve_routed_deps(ctx, "data", rule)?
        } else {
            Vec::new()
        };
        if service_graph.is_some() {
            if let Some(conflict) = routed
                .iter()
                .find(|a| a.path.starts_with(".anneal-services"))
            {
                return Err(error(format!(
                    "input path `{}` uses reserved `.anneal-services` directory \
                     when `services` are declared",
                    conflict.path.display()
                )));
            }
        }
        for art in &routed {
            if art.path.starts_with("node_modules") {
                return Err(error(format!(
                    "data destination `{}` collides with `node_modules`",
                    art.path.display()
                )));
            }
        }

        // Resolve manifest + optional lockfile once only when at least one script is scoped.
        let base_sources = if any_scoped {
            Some(resolve_base_manifests(ctx, has_own_lockfile)?)
        } else {
            None
        };
        // Resolve target-level `srcs` once when set.
        let shared_scoped_sources = match target_srcs {
            Some(list) => Some(resolve_scoped_sources(
                ctx,
                list,
                "`srcs`",
                base_sources.as_ref().expect("base_sources when scoped"),
            )?),
            None => None,
        };
        // Only sweep the whole package if at least one script omits scoped inputs.
        let mut unscoped_sources: Option<Vec<Artifact>> = None;

        let attach_modules = |builder: ActionBuilder| -> ActionBuilder {
            builder.dependency_tree_input(
                "node_modules",
                "node_modules",
                install_id,
                install_output,
            )
        };

        for (name, spec) in scripts {
            if name.is_empty() || name.starts_with('-') || name.contains(['/', '\0']) {
                return Err(error(format!("invalid script name {name:?}")));
            }
            let spec = spec
                .as_dict()
                .ok_or_else(|| error(format!("scripts[{name:?}] must be a table")))?;
            let kind = spec
                .get("kind")
                .and_then(AttrValue::as_str)
                .ok_or_else(|| {
                    error(format!(
                        "scripts[{name:?}] requires a string `kind` (\"test\" or \"build\")"
                    ))
                })?;
            let deterministic = match spec.get("deterministic") {
                None => false,
                Some(AttrValue::Bool(b)) => *b,
                Some(_) => {
                    return Err(error(format!(
                        "scripts[{name:?}].deterministic must be a bool"
                    )));
                }
            };
            let script_env = parse_script_env(name, spec.get("env"))?;
            let mut merged_env = target_env.clone();
            for (k, v) in script_env {
                merged_env.insert(k, v);
            }
            let policy = if deterministic {
                CachePolicy::Deterministic
            } else {
                CachePolicy::NonCacheable
            };

            let (script_scoped_sources, is_scoped): (Option<Vec<Artifact>>, bool) =
                if shared_scoped_sources.is_some() {
                    (None, true)
                } else if let Some(inputs_val) = spec.get("inputs") {
                    let list = inputs_val.as_string_list().ok_or_else(|| {
                        error(format!(
                            "scripts[{name:?}].inputs must be a list of strings"
                        ))
                    })?;
                    let origin = format!("`scripts[{name:?}].inputs`");
                    (
                        Some(resolve_scoped_sources(
                            ctx,
                            list,
                            &origin,
                            base_sources.as_ref().expect("base_sources when scoped"),
                        )?),
                        true,
                    )
                } else {
                    if unscoped_sources.is_none() {
                        unscoped_sources = Some(ctx.script_sources(IGNORED_DIRS)?);
                    }
                    (None, false)
                };

            let sources: &[Artifact] = if let Some(ref own) = script_scoped_sources {
                own.as_slice()
            } else if let Some(ref shared) = shared_scoped_sources {
                shared.as_slice()
            } else {
                unscoped_sources
                    .as_deref()
                    .expect("unscoped sources populated lazily")
            };

            if service_graph.is_some() {
                if let Some(conflict) = sources
                    .iter()
                    .find(|a| a.path.starts_with(".anneal-services"))
                {
                    return Err(error(format!(
                        "input path `{}` uses reserved `.anneal-services` directory \
                         when `services` are declared",
                        conflict.path.display()
                    )));
                }
            }
            if is_scoped {
                validate_routed_collisions(name, sources, &routed)?;
            }

            match kind {
                "test" => {
                    if spec.contains_key("outputs") || spec.contains_key("output_dirs") {
                        return Err(error(format!(
                            "scripts[{name:?}] with kind \"test\" cannot declare `outputs` or `output_dirs`"
                        )));
                    }
                    let use_services = match spec.get("services") {
                        None => service_graph.is_some(),
                        Some(AttrValue::Bool(true)) => {
                            if service_graph.is_none() {
                                return Err(error(format!(
                                    "scripts[{name:?}] sets `services = True`, \
                                     but target declares no `services`"
                                )));
                            }
                            true
                        }
                        Some(AttrValue::Bool(false)) => false,
                        Some(_) => {
                            return Err(error(format!(
                                "scripts[{name:?}].services must be a bool"
                            )));
                        }
                    };
                    if use_services && deterministic {
                        return Err(error(format!(
                            "scripts[{name:?}] cannot set `deterministic = True` \
                             when `services` are attached; service-backed tests are always uncached"
                        )));
                    }
                    let timeout_ms = match spec.get("timeout_ms") {
                        None => None,
                        Some(AttrValue::Int(n)) if (100..=3_600_000).contains(n) => Some(*n as u64),
                        Some(AttrValue::Int(n)) => {
                            return Err(error(format!(
                                "scripts[{name:?}].timeout_ms must be between 100 and 3600000, got {n}"
                            )));
                        }
                        Some(_) => {
                            return Err(error(format!(
                                "scripts[{name:?}].timeout_ms must be an integer"
                            )));
                        }
                    };

                    let inner_argv = test_script_argv(name);
                    let action_id = format!("{rule} test {label} {name}");
                    let action = if use_services {
                        any_service_test = true;
                        let graph = service_graph.as_ref().expect("checked use_services");
                        let (sup_python, sup_cmd) =
                            service_supervisor.as_ref().expect("supervisor prepared");
                        let mut builder = attach_modules(
                            route_data_inputs(
                                with_sources(
                                    with_env(
                                        Action::builder(action_id, sup_cmd.clone()),
                                        node,
                                        runtime,
                                    ),
                                    sources,
                                ),
                                &routed,
                            )
                            .test_action()
                            .configured(ctx.config().clone(), Vec::new()),
                        );
                        if let Some(ms) = timeout_ms {
                            builder = builder.timeout_ms(ms);
                        }
                        crate::service::attach_services(
                            ctx,
                            builder,
                            sup_python.clone(),
                            graph,
                            inner_argv,
                            &merged_env,
                            rule,
                        )?
                    } else {
                        let mut builder = attach_modules(
                            route_data_inputs(
                                with_sources(
                                    with_env(Action::builder(action_id, inner_argv), node, runtime),
                                    sources,
                                ),
                                &routed,
                            )
                            .test_action()
                            .configured(ctx.config().clone(), Vec::new()),
                        );
                        for (k, v) in merged_env {
                            builder = builder.env(k, v);
                        }
                        if let Some(ms) = timeout_ms {
                            builder = builder.timeout_ms(ms);
                        }
                        builder.cache_policy(policy)
                    };
                    let action = if loopback {
                        crate::service::allow_loopback(action)
                    } else {
                        action
                    };
                    actions.push(action.try_build()?);
                }
                "build" => {
                    if spec.contains_key("services") {
                        return Err(error(format!(
                            "scripts[{name:?}] with kind \"build\" cannot attach `services`; \
                             only \"test\" scripts support services"
                        )));
                    }
                    if spec.contains_key("timeout_ms") {
                        return Err(error(format!(
                            "scripts[{name:?}] with kind \"build\" does not support `timeout_ms`"
                        )));
                    }
                    let outs: Vec<String> = match spec.get("outputs") {
                        None => Vec::new(),
                        Some(v) => v
                            .as_string_list()
                            .ok_or_else(|| {
                                error(format!(
                                    "scripts[{name:?}].outputs must be a list of strings"
                                ))
                            })?
                            .to_vec(),
                    };
                    let out_dirs: Vec<String> = match spec.get("output_dirs") {
                        None => Vec::new(),
                        Some(v) => v
                            .as_string_list()
                            .ok_or_else(|| {
                                error(format!(
                                    "scripts[{name:?}].output_dirs must be a list of strings"
                                ))
                            })?
                            .to_vec(),
                    };
                    let stamp_only = outs.is_empty() && out_dirs.is_empty();
                    if stamp_only
                        && !matches!(
                            name.as_str(),
                            "check" | "typecheck" | "type-check" | "check-types"
                        )
                    {
                        return Err(error(format!(
                            "scripts[{name:?}] with kind \"build\" must declare \
                             at least one entry in `outputs` or `output_dirs`"
                        )));
                    }
                    if is_scoped {
                        validate_build_outputs(name, &outs, &out_dirs, sources, &routed)?;
                    }

                    let action_id = format!("{rule} build {label} {name}");
                    let stamp = format!(".anneal/{name}.ok");
                    let mut builder = route_data_inputs(
                        with_sources(
                            with_env(
                                Action::builder(
                                    action_id.clone(),
                                    build_script_argv(name, stamp_only.then_some(&stamp)),
                                ),
                                node,
                                runtime,
                            ),
                            sources,
                        ),
                        &routed,
                    );
                    for (k, v) in merged_env {
                        builder = builder.env(k, v);
                    }

                    let mut script_provided = Vec::new();
                    if stamp_only {
                        builder = builder.output("stamp", &stamp);
                        script_provided.push(Artifact {
                            path: stamp.into(),
                            source: ArtifactSource::Output {
                                action: action_id.clone(),
                                name: "stamp".to_owned(),
                            },
                            kind: ArtifactKind::File,
                        });
                    }
                    for out in &outs {
                        builder = builder.output(out.clone(), PathBuf::from(out));
                        let art = Artifact {
                            path: PathBuf::from(out),
                            source: ArtifactSource::Output {
                                action: action_id.clone(),
                                name: out.clone(),
                            },
                            kind: ArtifactKind::File,
                        };
                        script_provided.push(art.clone());
                        provided.push(art);
                    }
                    for dir in &out_dirs {
                        builder = builder.output_tree(dir.clone(), PathBuf::from(dir));
                        let art = Artifact {
                            path: PathBuf::from(dir),
                            source: ArtifactSource::Output {
                                action: action_id.clone(),
                                name: dir.clone(),
                            },
                            kind: ArtifactKind::Tree,
                        };
                        script_provided.push(art.clone());
                        provided.push(art);
                    }
                    groups.insert(
                        name.clone(),
                        FileSet {
                            files: script_provided,
                        },
                    );
                    // Attach warm sandbox reuse only to unscoped incremental build/check
                    // scripts (such as `typecheck`, which re-runs on every source edit).
                    // Scoped generators (`srcs` / `inputs`) already hit cache on UI edits
                    // and avoid duplicating a separate persistent `node_modules` copy on disk.
                    let warm_state = if incremental && !is_scoped {
                        if let Some(lock_digest) = lock_digest_for_warm {
                            Some(ctx.declare_state(PersistentStateDecl {
                                namespace: "npm-script-warm",
                                shard: vec![
                                    format!("node={}", node.identity()),
                                    format!("runtime={}", runtime.identity()),
                                    format!("install={install_id}"),
                                    format!("lock={}", lock_digest.to_hex()),
                                    format!("script={name}"),
                                    format!("platform={}", ctx.config().platform().target_triple()),
                                ],
                                kind: StateKind::Interleaved {
                                    concurrency: Concurrency::Exclusive,
                                    attestation: Attestation {
                                        epoch: NPM_WARM_EPOCH,
                                        rationale: "npm_workspace build script warm reuse keeps \
                                            verified private node_modules in place under \
                                            WarmManifest drift sync and layout checks, sharded by \
                                            lockfile, toolchains, and script name; no state paths, \
                                            so the executor keeps only staged inputs between runs",
                                    },
                                },
                                paths: Vec::new(),
                            })?)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let action =
                        attach_modules(builder.configured(ctx.config().clone(), Vec::new()))
                            .mutate_state_opt(warm_state.as_ref())?
                            .cache_policy(policy)
                            .try_build()?;
                    actions.push(action);
                }
                other => {
                    return Err(error(format!(
                        "scripts[{name:?}] has unknown kind {other:?}; \
                         expected \"test\" or \"build\""
                    )));
                }
            }
        }
    }

    if service_graph.is_some() && !any_service_test {
        return Err(error(
            "`services` requires at least one `kind = \"test\"` script in `scripts` \
             with services enabled",
        ));
    }

    if let Some(typecheck) = ["typecheck", "type-check", "check-types"]
        .iter()
        .find_map(|key| groups.get(*key).cloned())
    {
        groups.entry("check".to_owned()).or_insert(typecheck);
    }
    let providers = if provided.is_empty() && groups.is_empty() {
        ProviderSet::default()
    } else {
        ProviderSet {
            files: (!provided.is_empty()).then_some(FileSet { files: provided }),
            groups,
            service: None,
        }
    };

    Ok(Analysis { actions, providers })
}

fn resolve_base_manifests(
    ctx: &RuleContext,
    has_own_lockfile: bool,
) -> Result<BTreeMap<PathBuf, Artifact>, RuleError> {
    let mut base = BTreeMap::new();
    let pkg_json = resolve_declared_source(ctx, Path::new("package.json"), "`package.json`")?;
    base.insert(pkg_json.path.clone(), pkg_json);

    let lock_rel = Path::new("package-lock.json");
    if has_own_lockfile {
        let lock = resolve_declared_source(ctx, lock_rel, "`package-lock.json`")?;
        base.insert(lock.path.clone(), lock);
    } else if ctx.attrs().get("src").is_some() {
        if ctx.package_file_exists(lock_rel) {
            let lock = ctx.source_artifact(lock_rel)?;
            base.insert(lock.path.clone(), lock);
        }
    } else {
        let lock_abs = local_package_dir(ctx).join(lock_rel);
        match std::fs::symlink_metadata(&lock_abs) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(error(
                        "`package-lock.json` must be a regular file, not a symlink",
                    ));
                }
                if !meta.is_file() {
                    return Err(error("`package-lock.json` must be a regular file"));
                }
                let lock = resolve_declared_source(ctx, lock_rel, "`package-lock.json`")?;
                base.insert(lock.path.clone(), lock);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ctx.record_absent_path(lock_rel),
            Err(error) => {
                return Err(RuleError::Source {
                    path: lock_rel.to_path_buf(),
                    error,
                });
            }
        }
    }
    Ok(base)
}

fn resolve_scoped_sources(
    ctx: &RuleContext,
    entries: &[String],
    origin: &str,
    base_sources: &BTreeMap<PathBuf, Artifact>,
) -> Result<Vec<Artifact>, RuleError> {
    let mut seen_declared = BTreeSet::new();
    let mut resolved = base_sources.clone();

    for raw in entries {
        let rel = validate_scoped_path(raw, origin)?;
        if !seen_declared.insert(rel.clone()) {
            return Err(error(format!(
                "duplicate path `{}` in {origin}",
                rel.display()
            )));
        }
        // `package.json` and `package-lock.json` are always auto-included when
        // present; allow listing them explicitly without treating them as
        // duplicate collisions, while still failing if a user explicitly lists
        // `package-lock.json` when it does not exist.
        if resolved.contains_key(&rel) {
            continue;
        }
        let art = resolve_declared_source(ctx, &rel, origin)?;
        resolved.insert(rel, art);
    }

    Ok(resolved.into_values().collect())
}

fn validate_scoped_path(raw: &str, origin: &str) -> Result<PathBuf, RuleError> {
    if raw.is_empty() {
        return Err(error(format!("{origin} entries must not be empty")));
    }
    if raw.contains(['\0', '\r', '\n', '\\']) {
        return Err(error(format!(
            "{origin} path {raw:?} contains invalid characters (NUL, newline, or backslash)"
        )));
    }
    if raw.starts_with('/') {
        return Err(error(format!(
            "{origin} path {raw:?} must be package-relative, not absolute"
        )));
    }
    if raw.ends_with('/') {
        return Err(error(format!(
            "{origin} path {raw:?} ends with `/`; list explicit package-relative files, not directories"
        )));
    }
    if raw.contains("//") {
        return Err(error(format!(
            "{origin} path {raw:?} must not contain empty path segments (`//`)"
        )));
    }
    if raw.contains(['*', '?']) {
        return Err(error(format!(
            "{origin} path {raw:?} uses glob syntax, which is not supported; \
             list explicit package-relative file paths (or omit scoped inputs to include the whole package)"
        )));
    }

    let mut rel = PathBuf::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(seg) => rel.push(seg),
            Component::CurDir => {
                return Err(error(format!(
                    "{origin} path {raw:?} must not contain `.` components"
                )));
            }
            Component::ParentDir => {
                return Err(error(format!(
                    "{origin} path {raw:?} must not escape the package (`..`)"
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(error(format!(
                    "{origin} path {raw:?} must be package-relative"
                )));
            }
        }
    }
    if rel.as_os_str().is_empty() {
        return Err(error(format!("{origin} entries must not be empty")));
    }

    if let Some(Component::Normal(first)) = rel.components().next() {
        if let Some(first_str) = first.to_str() {
            if first_str == "node_modules" {
                return Err(error(format!(
                    "{origin} path {raw:?} cannot reference `node_modules` \
                     (provided by the locked npm installation)"
                )));
            }
            if matches!(
                first_str,
                ".git"
                    | ".anneal"
                    | ".anneal-npm"
                    | ".pnpm-store"
                    | ".anneal-pnpm-seed"
                    | ".anneal-services"
                    | ".npmrc"
                    | "npm-shrinkwrap.json"
            ) {
                return Err(error(format!(
                    "{origin} path {raw:?} references reserved or unsupported path `{first_str}`"
                )));
            }
        }
    }

    Ok(rel)
}

fn resolve_declared_source(
    ctx: &RuleContext,
    rel: &Path,
    origin: &str,
) -> Result<Artifact, RuleError> {
    if ctx.attrs().get("src").is_some() {
        // External sources live in CAS (already verified non-symlink regular
        // files with executable mode preserved).
        return ctx.source_artifact(rel).map_err(|_| {
            error(format!(
                "{origin} path `{}` does not exist in external package",
                rel.display()
            ))
        });
    }

    let pkg_dir = local_package_dir(ctx);
    let components: Vec<_> = rel.components().collect();
    let mut cur = pkg_dir;
    let mut is_executable = false;

    for (idx, comp) in components.iter().enumerate() {
        let Component::Normal(seg) = comp else {
            return Err(error(format!(
                "{origin} path `{}` must be a clean package-relative path",
                rel.display()
            )));
        };
        cur.push(seg);
        let meta = std::fs::symlink_metadata(&cur).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                error(format!(
                    "{origin} path `{}` does not exist in package",
                    rel.display()
                ))
            } else {
                RuleError::Source {
                    path: rel.to_path_buf(),
                    error: e,
                }
            }
        })?;
        if meta.file_type().is_symlink() {
            return Err(error(format!(
                "{origin} path `{}` traverses or names a symlink, which is not allowed",
                rel.display()
            )));
        }
        let is_last = idx + 1 == components.len();
        if !is_last {
            if !meta.is_dir() {
                return Err(error(format!(
                    "{origin} path `{}` has a non-directory parent component",
                    rel.display()
                )));
            }
            if cur.join("anneal.toml").is_file() {
                return Err(error(format!(
                    "{origin} path `{}` crosses into a nested standalone Anneal workspace",
                    rel.display()
                )));
            }
        } else {
            if meta.is_dir() {
                return Err(error(format!(
                    "{origin} path `{}` is a directory; list explicit package-relative files",
                    rel.display()
                )));
            }
            if !meta.is_file() {
                return Err(error(format!(
                    "{origin} path `{}` must be a regular file",
                    rel.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                is_executable = meta.permissions().mode() & 0o111 != 0;
            }
        }
    }

    let mut artifact = ctx.source_artifact(rel)?;
    if is_executable {
        artifact.kind = ArtifactKind::Executable;
    }
    Ok(artifact)
}

fn local_package_dir(ctx: &RuleContext) -> PathBuf {
    let pkg = ctx.label().package();
    if pkg.is_empty() {
        ctx.workspace_root()
    } else {
        ctx.workspace_root().join(pkg)
    }
}

fn validate_routed_collisions(
    script_name: &str,
    sources: &[Artifact],
    routed: &[Artifact],
) -> Result<(), RuleError> {
    for dat in routed {
        for src in sources {
            if paths_overlap(&src.path, &dat.path) {
                return Err(error(format!(
                    "scripts[{script_name:?}] input `{}` collides with routed `data` destination `{}`",
                    src.path.display(),
                    dat.path.display()
                )));
            }
        }
    }
    Ok(())
}

fn validate_build_outputs(
    script_name: &str,
    outs: &[String],
    out_dirs: &[String],
    sources: &[Artifact],
    routed: &[Artifact],
) -> Result<(), RuleError> {
    for (field, list) in [("outputs", outs), ("output_dirs", out_dirs)] {
        for raw in list {
            let rel = validate_output_path(raw, script_name, field)?;
            for src in sources {
                if paths_overlap(&rel, &src.path) {
                    return Err(error(format!(
                        "scripts[{script_name:?}].{field} path `{}` overlaps input `{}`",
                        rel.display(),
                        src.path.display()
                    )));
                }
            }
            for dat in routed {
                if paths_overlap(&rel, &dat.path) {
                    return Err(error(format!(
                        "scripts[{script_name:?}].{field} path `{}` overlaps routed `data` destination `{}`",
                        rel.display(),
                        dat.path.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

fn validate_output_path(raw: &str, script_name: &str, field: &str) -> Result<PathBuf, RuleError> {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains("//")
        || raw.contains(['\0', '\r', '\n', '\\'])
    {
        return Err(error(format!(
            "scripts[{script_name:?}].{field} path {raw:?} must be a clean package-relative path"
        )));
    }
    let mut rel = PathBuf::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(seg) => rel.push(seg),
            _ => {
                return Err(error(format!(
                    "scripts[{script_name:?}].{field} path {raw:?} must be a clean package-relative path"
                )));
            }
        }
    }
    if let Some(Component::Normal(first)) = rel.components().next() {
        if let Some(first_str) = first.to_str() {
            if matches!(
                first_str,
                "node_modules" | ".anneal" | ".anneal-npm" | ".git" | ".anneal-services"
            ) {
                return Err(error(format!(
                    "scripts[{script_name:?}].{field} path {raw:?} uses reserved path `{first_str}`"
                )));
            }
        }
    }
    Ok(rel)
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

fn validate_npm_user_env(env: &BTreeMap<String, String>) -> Result<(), RuleError> {
    crate::rules::validate_user_env("npm_workspace", env)?;
    const RESERVED: &[&str] = &[
        "PATH",
        "npm_config_offline",
        "npm_config_ignore_scripts",
        "npm_config_store_dir",
        "npm_config_script_shell",
        "pnpm_config_verify_deps_before_run",
    ];
    for key in env.keys() {
        if RESERVED.contains(&key.as_str()) {
            return Err(error(format!(
                "`env` cannot override reserved isolation variable `{key}`"
            )));
        }
    }
    Ok(())
}

fn parse_script_env(
    script: &str,
    val: Option<&AttrValue>,
) -> Result<BTreeMap<String, String>, RuleError> {
    let Some(val) = val else {
        return Ok(BTreeMap::new());
    };
    let dict = val
        .as_dict()
        .ok_or_else(|| error(format!("scripts[{script:?}].env must be a dict")))?;
    let mut out = BTreeMap::new();
    for (k, v) in dict {
        let s = v
            .as_str()
            .ok_or_else(|| error(format!("scripts[{script:?}].env[{k:?}] must be a string")))?;
        out.insert(k.clone(), s.to_owned());
    }
    validate_npm_user_env(&out)?;
    Ok(out)
}

fn with_sources(mut builder: ActionBuilder, sources: &[Artifact]) -> ActionBuilder {
    for artifact in sources {
        let name = artifact.path.to_string_lossy().into_owned();
        let digest = match &artifact.source {
            ArtifactSource::Source(digest) => *digest,
            ArtifactSource::Output { .. } => unreachable!("source artifacts are always a Source"),
        };
        builder = if artifact.kind == ArtifactKind::Executable {
            builder.data_executable_input(name, artifact.path.clone(), InputSource::Blob(digest))
        } else {
            builder.source_input(name, artifact.path.clone(), digest)
        };
    }
    builder
}
