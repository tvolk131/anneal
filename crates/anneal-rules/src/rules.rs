//! The Milestone 1 first-party rules and their registry.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anneal_action::Action;

use crate::context::RuleContext;
use crate::providers::{
    resolve_routed_deps, route_data_inputs, Artifact, ArtifactSource, FileSet, ProviderSet,
};
use crate::rule::{Analysis, Rule, RuleError};
use crate::schema::{AttrSchema, AttrType};
use crate::toolchain::{resolve_base_runtime, resolve_named_toolchain};

const FILEGROUP_SCHEMA: &[AttrSchema] = &[AttrSchema::required("srcs", AttrType::StringList)];
const COMMAND_TEST_SCHEMA: &[AttrSchema] = &[
    AttrSchema::optional("srcs", AttrType::StringList),
    AttrSchema::optional("deps", AttrType::LabelOrMap),
    AttrSchema::optional("services", AttrType::LabelList),
    AttrSchema::optional("test_network", AttrType::String),
    AttrSchema::optional("toolchains", AttrType::StringList),
    AttrSchema::optional("env", AttrType::Dict),
    AttrSchema::required("cmd", AttrType::String),
    AttrSchema::optional("timeout_ms", AttrType::Int),
    AttrSchema::optional("deterministic", AttrType::Bool),
];
const ALIAS_SCHEMA: &[AttrSchema] = &[AttrSchema::required("actual", AttrType::Label)];
const GENRULE_SCHEMA: &[AttrSchema] = &[
    AttrSchema::optional("srcs", AttrType::StringList),
    AttrSchema::optional("deps", AttrType::LabelOrMap),
    AttrSchema::optional("outs", AttrType::StringList),
    AttrSchema::optional("out_dirs", AttrType::StringList),
    AttrSchema::optional("toolchains", AttrType::StringList),
    AttrSchema::optional("env", AttrType::Dict),
    AttrSchema::required("cmd", AttrType::String),
    // An explicit claim that `cmd` is a pure function of its inputs (same
    // inputs ⇒ byte-identical outputs). Opt-in caching: without it the command
    // runs every time, because an arbitrary shell command's reproducibility
    // cannot be assumed (TODO.md P0 #3 — the wrong-output-under-a-valid-key
    // hazard). A false claim poisons the cache with stale entries; the claim
    // is the rule author's to make, not the engine's.
    AttrSchema::optional("deterministic", AttrType::Bool),
];

/// `filegroup(name, srcs)` — groups source files into a target. No actions; exposes
/// a [`FileSet`] of the resolved sources.
pub struct FileGroup;

impl Rule for FileGroup {
    fn kind(&self) -> &'static str {
        "filegroup"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        FILEGROUP_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let srcs = ctx.attrs().string_list("srcs")?;
        let mut files = Vec::with_capacity(srcs.len());
        for src in srcs {
            files.push(ctx.source_artifact(Path::new(src))?);
        }
        Ok(Analysis {
            actions: Vec::new(),
            providers: ProviderSet {
                files: Some(FileSet { files }),
                ..Default::default()
            },
        })
    }
}

/// `alias(name, actual)` — an alternate name for another target. No actions; forwards
/// the providers of its single dependency.
pub struct Alias;

impl Rule for Alias {
    fn kind(&self) -> &'static str {
        "alias"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        ALIAS_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let dep = ctx.deps().first().ok_or_else(|| {
            RuleError::Message("alias requires its `actual` target to be resolved".to_owned())
        })?;
        // Providers forward to dependents; routing does not. routed-data lives on a
        // target's own action inputs, and an alias emits none — so it structurally
        // routes nothing (no actions ⇒ no mirror_to_tree inputs ⇒ empty derived view),
        // exactly the intended cross-package behavior, now without a special case.
        Ok(Analysis {
            actions: Vec::new(),
            providers: dep.providers.clone(),
        })
    }
}

/// `genrule(name, srcs, outs, cmd)` — the generic "run a command, produce outputs"
/// escape hatch. Emits one [`Action`]: `sh -c <cmd>` with `srcs` materialized as
/// inputs and `outs` captured as outputs. `cmd` may use `$(SRCS)` and `$(OUTS)`,
/// which expand to the space-joined input and output paths.
pub struct GenRule;

impl Rule for GenRule {
    fn kind(&self) -> &'static str {
        "genrule"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        GENRULE_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let direct_srcs = ctx.attrs().string_list_opt("srcs")?;
        let outs = ctx.attrs().string_list_opt("outs")?;
        let out_dirs = ctx.attrs().string_list_opt("out_dirs")?;
        let cmd = ctx.attrs().string("cmd")?;

        if outs.is_empty() && out_dirs.is_empty() {
            return Err(RuleError::Message(
                "genrule must declare at least one output in `outs` or `out_dirs`".to_owned(),
            ));
        }

        // Inputs = direct source files + every file/tree provided by `deps` targets.
        let mut inputs: Vec<Artifact> = Vec::new();
        for src in direct_srcs {
            inputs.push(ctx.source_artifact(Path::new(src))?);
        }
        inputs.extend(resolve_routed_deps(ctx, "deps", "genrule")?);

        // `$(SRCS)` expands to every input path; `$(OUTS)` to every file/dir output path.
        let srcs_joined = inputs
            .iter()
            .map(|a| a.path.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let all_outs: Vec<&str> = outs
            .iter()
            .chain(out_dirs.iter())
            .map(String::as_str)
            .collect();
        let expanded = cmd
            .replace("$(SRCS)", &srcs_joined)
            .replace("$(OUTS)", &all_outs.join(" "));

        let runtime = resolve_base_runtime(ctx)?;
        let extra_toolchain_names = ctx.attrs().string_list_opt("toolchains")?;

        let action_id = format!("genrule {}", ctx.label());
        let command = vec!["sh".to_owned(), "-c".to_owned(), expanded];
        let mut builder = Action::builder(action_id.clone(), command).toolchain(runtime);
        let mut merged_env: BTreeMap<String, String> = BTreeMap::new();
        for tc_name in extra_toolchain_names {
            let (tc, tc_env) = resolve_named_toolchain(ctx, tc_name)?;
            builder = builder.toolchain(tc);
            for (k, v) in tc_env {
                if let Some(prev) = merged_env.get(&k) {
                    if prev != &v {
                        return Err(RuleError::Message(format!(
                            "genrule: toolchain `{tc_name}` sets env `{k}` to {v:?}, \
                             conflicting with {prev:?} from an earlier toolchain"
                        )));
                    }
                } else {
                    merged_env.insert(k, v);
                }
            }
        }
        let user_env = ctx.attrs().string_map_opt("env")?;
        validate_user_env("genrule", &user_env)?;
        for (k, v) in user_env {
            merged_env.insert(k, v);
        }
        for (k, v) in merged_env {
            builder = builder.env(k, v);
        }
        builder = route_data_inputs(builder, &inputs);
        for out in outs {
            builder = builder.output(out.clone(), PathBuf::from(out));
        }
        for dir in out_dirs {
            builder = builder.output_tree(dir.clone(), PathBuf::from(dir));
        }
        builder = builder.configured(ctx.config().clone(), Vec::new());

        let mut provided_outputs: Vec<Artifact> = outs
            .iter()
            .map(|out| Artifact {
                path: PathBuf::from(out),
                source: ArtifactSource::Output {
                    action: action_id.clone(),
                    name: out.clone(),
                },
                kind: anneal_action::ArtifactKind::File,
            })
            .collect();
        provided_outputs.extend(out_dirs.iter().map(|dir| Artifact {
            path: PathBuf::from(dir),
            source: ArtifactSource::Output {
                action: action_id.clone(),
                name: dir.clone(),
            },
            kind: anneal_action::ArtifactKind::Tree,
        }));

        // Cache policy (P0 #3, resolved): an arbitrary command is
        // `NonCacheable` by default — caching it would assume a purity the
        // engine cannot verify. `deterministic = True` is the explicit opt-in
        // claim; a fixed-output pin is the other (future) earned path.
        let deterministic = ctx.attrs().bool_opt("deterministic")?.unwrap_or(false);
        let builder = if deterministic {
            builder.cache_policy(anneal_action::CachePolicy::Deterministic)
        } else {
            builder.cache_policy(anneal_action::CachePolicy::NonCacheable)
        };

        Ok(Analysis {
            actions: vec![builder.try_build()?],
            providers: ProviderSet {
                files: Some(FileSet {
                    files: provided_outputs,
                }),
                ..Default::default()
            },
        })
    }
}

/// `command_test(name, cmd, srcs?, deps?, toolchains?, deterministic?)` — first-class
/// sealed test primitive for `.bzl` macros, linters, and smoke tests.
///
/// Registers a `results.txt` test terminal (`ANNEAL_TEST_EXIT=<code>`) with an empty
/// `ProviderSet`, so `anneal build` prunes it while `anneal test` and `anneal test --base`
/// demand, execute, and summarize it. Non-cacheable by default unless `deterministic = True`.
pub struct CommandTest;

impl Rule for CommandTest {
    fn kind(&self) -> &'static str {
        "command_test"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        COMMAND_TEST_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let direct_srcs = ctx.attrs().string_list_opt("srcs")?;
        let cmd = ctx.attrs().string("cmd")?;

        let mut inputs: Vec<Artifact> = Vec::new();
        for src in direct_srcs {
            inputs.push(ctx.source_artifact(Path::new(src))?);
        }
        inputs.extend(resolve_routed_deps(ctx, "deps", "command_test")?);

        let srcs_joined = inputs
            .iter()
            .map(|a| a.path.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let expanded = cmd.replace("$(SRCS)", &srcs_joined);

        let service_graph = crate::service::resolve_service_graph(ctx, "services", "command_test")?;
        let timeout_ms =
            crate::service::int_opt_u64(ctx.attrs(), "timeout_ms", 100, 3_600_000, "command_test")?;
        let deterministic = ctx.attrs().bool_opt("deterministic")?.unwrap_or(false);
        if service_graph.is_some() && deterministic {
            return Err(RuleError::Message(
                "command_test: `deterministic = True` is not allowed when `services` are declared; \
                 service-backed tests are always uncached"
                    .to_owned(),
            ));
        }
        if service_graph.is_some()
            && inputs
                .iter()
                .any(|a| a.path.starts_with(".anneal-services"))
        {
            return Err(RuleError::Message(
                "command_test: inputs under reserved `.anneal-services` directory are not allowed \
                 when `services` are declared"
                    .to_owned(),
            ));
        }

        let runtime = resolve_base_runtime(ctx)?;
        let extra_toolchain_names = ctx.attrs().string_list_opt("toolchains")?;

        let action_id = format!("command_test {}", ctx.label());
        let inner_command = vec!["sh".to_owned(), "-c".to_owned(), expanded];
        let supervisor_setup = if service_graph.is_some() {
            Some(crate::service::prepare_supervisor(ctx)?)
        } else {
            None
        };
        let action_command = supervisor_setup
            .as_ref()
            .map(|(_, cmd)| cmd.clone())
            .unwrap_or_else(|| inner_command.clone());

        let mut builder = Action::builder(action_id, action_command)
            .toolchain(runtime)
            .test_action();
        let mut merged_env: BTreeMap<String, String> = BTreeMap::new();
        for tc_name in extra_toolchain_names {
            let (tc, tc_env) = resolve_named_toolchain(ctx, tc_name)?;
            builder = builder.toolchain(tc);
            for (k, v) in tc_env {
                if let Some(prev) = merged_env.get(&k) {
                    if prev != &v {
                        return Err(RuleError::Message(format!(
                            "command_test: toolchain `{tc_name}` sets env `{k}` to {v:?}, \
                             conflicting with {prev:?} from an earlier toolchain"
                        )));
                    }
                } else {
                    merged_env.insert(k, v);
                }
            }
        }
        let user_env = ctx.attrs().string_map_opt("env")?;
        validate_user_env("command_test", &user_env)?;
        if service_graph.is_none() {
            for (k, v) in &user_env {
                merged_env.insert(k.clone(), v.clone());
            }
        }
        for (k, v) in merged_env {
            builder = builder.env(k, v);
        }
        builder = route_data_inputs(builder, &inputs).configured(ctx.config().clone(), Vec::new());
        if let Some(ms) = timeout_ms {
            builder = builder.timeout_ms(ms);
        }

        let builder =
            if let (Some(graph), Some((sup_python, _))) = (service_graph, supervisor_setup) {
                crate::service::attach_services(
                    ctx,
                    builder,
                    sup_python,
                    &graph,
                    inner_command,
                    &user_env,
                    "command_test",
                )?
            } else if deterministic {
                builder.cache_policy(anneal_action::CachePolicy::Deterministic)
            } else {
                builder.cache_policy(anneal_action::CachePolicy::NonCacheable)
            };
        let builder = if crate::service::test_loopback(ctx, "command_test")? {
            crate::service::allow_loopback(builder)
        } else {
            builder
        };

        Ok(Analysis {
            actions: vec![builder.try_build()?],
            providers: ProviderSet::default(),
        })
    }
}

/// Reject invalid environment variable keys (empty, `=`, NUL) at rule analysis
/// time with a clear rule-scoped diagnostic.
pub(crate) fn validate_user_env(
    rule: &str,
    env: &BTreeMap<String, String>,
) -> Result<(), RuleError> {
    for (k, v) in env {
        if k.is_empty() || k.contains('=') || k.contains('\0') {
            return Err(RuleError::Message(format!(
                "{rule}: invalid `env` key {k:?} (must be non-empty and contain no `=` or NUL)"
            )));
        }
        if v.contains('\0') {
            return Err(RuleError::Message(format!(
                "{rule}: `env[{k:?}]` value must not contain NUL bytes"
            )));
        }
    }
    Ok(())
}

/// A registry of rule kinds → implementations, looked up by the loader/analysis.
pub struct RuleRegistry {
    rules: BTreeMap<&'static str, Box<dyn Rule>>,
}

impl RuleRegistry {
    /// Look up a rule by kind, as written in a `BUILD` file.
    pub fn get(&self, kind: &str) -> Option<&dyn Rule> {
        self.rules.get(kind).map(Box::as_ref)
    }

    /// All registered rule kinds.
    pub fn kinds(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.rules.keys().copied()
    }
}

/// The Milestone 1 first-party rule set.
pub fn builtin_rules() -> RuleRegistry {
    let mut rules: BTreeMap<&'static str, Box<dyn Rule>> = BTreeMap::new();
    rules.insert("genrule", Box::new(GenRule));
    rules.insert("command_test", Box::new(CommandTest));
    rules.insert("filegroup", Box::new(FileGroup));
    rules.insert("alias", Box::new(Alias));
    rules.insert("http_file", Box::new(crate::http::HttpFile));
    rules.insert("github_repository", Box::new(crate::GithubRepository));
    rules.insert("git_repository", Box::new(crate::GitRepository));
    rules.insert("patch_tree", Box::new(crate::PatchTree));
    rules.insert("overlay_tree", Box::new(crate::OverlayTree));
    rules.insert("subtree", Box::new(crate::Subtree));
    rules.insert("service", Box::new(crate::Service));
    rules.insert("browser_test", Box::new(crate::BrowserTest));
    rules.insert("http_archive", Box::new(crate::http::HttpArchive));
    rules.insert("oci_image", Box::new(crate::oci::OciImage));
    rules.insert("tar_pkg", Box::new(crate::pkg::TarPkg));
    rules.insert(
        "cargo_workspace",
        Box::new(crate::cargo_workspace::CargoWorkspace),
    );
    rules.insert("nickel_eval", Box::new(crate::nickel_eval::NickelEval));
    rules.insert("npm_workspace", Box::new(crate::NpmWorkspace));
    rules.insert(
        "pnpm_workspace",
        Box::new(crate::pnpm_workspace::PnpmWorkspace),
    );
    rules.insert(
        "python_workspace",
        Box::new(crate::python_workspace::PythonWorkspace),
    );
    RuleRegistry { rules }
}
