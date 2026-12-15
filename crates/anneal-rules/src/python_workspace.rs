//! A locked uv workspace. Each action gets a fresh environment because venv
//! symlinks and script shebangs may contain absolute sandbox paths.

use std::collections::BTreeSet;
use std::path::Path;

use anneal_action::{Action, ArtifactKind, CachePolicy};

use crate::providers::{resolve_routed_deps, route_data_inputs};
use crate::toolchain::resolve_executable;
use crate::{
    Analysis, Artifact, ArtifactSource, AttrSchema, AttrType, FileSet, ProviderSet, Rule,
    RuleContext, RuleError,
};

pub struct PythonWorkspace;

impl Rule for PythonWorkspace {
    fn kind(&self) -> &'static str {
        "python_workspace"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        const SCHEMA: &[AttrSchema] = &[
            AttrSchema::required("srcs", AttrType::StringList),
            AttrSchema::optional("deps", AttrType::LabelOrMap),
            AttrSchema::optional("test", AttrType::StringList),
            AttrSchema::optional("wheel", AttrType::String),
            AttrSchema::optional("deterministic", AttrType::Bool),
        ];
        SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let attrs = ctx.attrs();
        let test = attrs.string_list_opt("test")?;
        if attrs.get("test").is_some() && (test.is_empty() || test[0].is_empty()) {
            return Err(RuleError::Message(
                "python_workspace: test must supply Python arguments, e.g. [\"-m\", \"unittest\"]"
                    .into(),
            ));
        }
        let wheel = attrs.string_opt("wheel")?;
        if let Some(name) = wheel {
            if !name.ends_with(".whl") || Path::new(name).file_name() != Some(name.as_ref()) {
                return Err(RuleError::Message(
                    "python_workspace: wheel must be a .whl filename without a directory".into(),
                ));
            }
        }

        let mut inputs = vec![
            ctx.source_artifact(Path::new("pyproject.toml"))?,
            ctx.source_artifact(Path::new("uv.lock"))?,
        ];
        for src in attrs.string_list("srcs")? {
            inputs.push(ctx.source_artifact(Path::new(src))?);
        }
        inputs.extend(resolve_routed_deps(ctx, "deps", self.kind())?);
        // route_data_inputs uses the path as the input key. Reject collisions
        // before a dependency can silently replace a manifest or source.
        let mut seen = BTreeSet::new();
        for input in &inputs {
            let path = &input.path;
            if [".venv", ".anneal-python", "dist"]
                .iter()
                .any(|p| path.starts_with(p))
                || !seen.insert(path)
            {
                return Err(RuleError::Message(format!(
                    "python_workspace: duplicate or reserved input path `{}`",
                    path.display()
                )));
            }
        }

        let (python, python_bin) = resolve_executable(ctx, "python", "python3")?;
        let (uv, uv_bin) = resolve_executable(ctx, "uv", "uv")?;
        let label = ctx.label();
        let action = |phase: &str, args: &[String]| {
            let mut command = vec![
                python_bin.clone(),
                "-I".into(),
                "-S".into(),
                "-B".into(),
                "-c".into(),
                include_str!("python_workspace.py").into(),
                uv_bin.clone(),
                phase.into(),
            ];
            command.extend_from_slice(args);
            let builder = Action::builder(format!("python_workspace {phase} {label}"), command)
                .toolchain(python.clone())
                .toolchain(uv.clone())
                .env("UV_OFFLINE", "1")
                .env("UV_NO_INDEX", "1")
                .env("UV_NO_CACHE", "1")
                .env("UV_NO_CONFIG", "1")
                .env("UV_NO_MANAGED_PYTHON", "1")
                .env("UV_PYTHON_DOWNLOADS", "never")
                .env("PYTHONNOUSERSITE", "1")
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .env("PYTHONHASHSEED", "0")
                .env("SOURCE_DATE_EPOCH", "315532800")
                .configured(ctx.config().clone(), []);
            route_data_inputs(builder, &inputs)
        };

        // The check is a real terminal even for a workspace without a wheel.
        // Tests and builds also consume every source directly: a constant
        // success stamp alone would not invalidate them after a source edit.
        let stamp = format!(".anneal-python/{}.ok", label.target());
        let check = action("check", std::slice::from_ref(&stamp))
            .output("check", &stamp)
            .try_build()?;
        let check_id = check.name().to_owned();
        let mut actions = vec![check];
        let mut providers = ProviderSet::default();
        let files = |path: &str, action: &str, name: &str| FileSet {
            files: vec![Artifact {
                path: path.into(),
                source: ArtifactSource::Output {
                    action: action.into(),
                    name: name.into(),
                },
                kind: ArtifactKind::File,
            }],
        };
        let checked = files(&stamp, &check_id, "check");
        providers.groups.insert("check".into(), checked.clone());
        providers.files = Some(checked);

        if let Some(wheel) = wheel {
            let output = format!("dist/{wheel}");
            let mut build = action("build", &[])
                .dependency_input(&stamp, &stamp, &check_id, "check")
                .output("wheel", &output);
            if !attrs.bool_opt("deterministic")?.unwrap_or(false) {
                build = build.cache_policy(CachePolicy::NonCacheable);
            }
            let build = build.try_build()?;
            let built = files(&output, build.name(), "wheel");
            providers.groups.insert("wheel".into(), built.clone());
            providers.files = Some(built);
            actions.push(build);
        }
        if !test.is_empty() {
            actions.push(
                action("test", test)
                    .dependency_input(&stamp, &stamp, &check_id, "check")
                    .test_action()
                    .cache_policy(CachePolicy::NonCacheable)
                    .try_build()?,
            );
        }
        Ok(Analysis { actions, providers })
    }
}
