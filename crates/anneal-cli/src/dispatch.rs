//! Staged setup for command dispatch. Each command arm asks only for the
//! stages it needs; the stages always run in the same order: `--infer`
//! validation, workspace root, inference activation, configuration axes,
//! workspace settings, then execution options.

use std::path::PathBuf;

use anneal_core::Configuration;

use crate::config::{build_config, build_exec_options, ConfigArgs, ExecOptions};
use crate::infer::{self, InferMode};
use crate::settings;

/// Global invocation state before the workspace root is resolved.
pub struct Invocation<'a> {
    pub args: &'a ConfigArgs,
    pub infer: Option<InferMode>,
    pub json: bool,
}

impl<'a> Invocation<'a> {
    /// Rejects `--infer` for a command that does not support it.
    pub fn without_inference(&self) -> Result<(), String> {
        if self.infer.is_some() {
            return Err(
                "--infer supports plan, verify, describe, owners, deps, rdeps, affected, build, check and test"
                    .into(),
            );
        }
        Ok(())
    }

    /// Resolves the workspace for a command that does not support `--infer`.
    pub fn workspace(&self) -> Result<Workspace<'a>, String> {
        self.without_inference()?;
        self.root()
    }

    /// Resolves the workspace and activates `--infer`. Keep the activation
    /// alive until the command completes so virtual packages stay installed.
    pub fn inferred(&self) -> Result<Workspace<'a>, String> {
        let mut workspace = self.root()?;
        workspace.activation = self
            .infer
            .map(|mode| infer::activate(&workspace.root, mode))
            .transpose()?;
        Ok(workspace)
    }

    fn root(&self) -> Result<Workspace<'a>, String> {
        let root = match &self.args.workspace_root {
            Some(dir) => std::path::absolute(dir)
                .map_err(|e| format!("resolving workspace root {}: {e}", dir.display()))?,
            None => std::env::current_dir().map_err(|e| format!("cannot read current dir: {e}"))?,
        };
        Ok(Workspace {
            root,
            activation: None,
            args: self.args,
            json: self.json,
        })
    }
}

/// How an executing command reads workspace settings.
pub enum Settings {
    /// Resolve `anneal.toml` and developer settings.
    Resolve,
    /// Resolve settings, pointing configuration errors at `toolchain doctor`.
    Doctor,
    /// Use defaults without reading workspace settings.
    Default,
}

pub struct Workspace<'a> {
    pub root: PathBuf,
    args: &'a ConfigArgs,
    pub activation: Option<infer::Activation>,
    json: bool,
}

impl Workspace<'_> {
    pub fn config(&self) -> Result<Configuration, String> {
        build_config(self.args)
    }

    pub fn settings(&self, config: &Configuration) -> Result<settings::Resolved, String> {
        settings::resolve(&self.root, self.args, config)
    }

    /// Configuration and execution options with JSON output applied.
    pub fn exec(&self, settings: Settings) -> Result<(Configuration, ExecOptions), String> {
        let (config, mut opts) = self.exec_verbose(settings)?;
        opts.verbose &= !opts.json;
        Ok((config, opts))
    }

    /// Like [`Self::exec`], but keeps `--verbose` under JSON output.
    pub fn exec_verbose(&self, settings: Settings) -> Result<(Configuration, ExecOptions), String> {
        let config = self.config()?;
        let resolved = match settings {
            Settings::Resolve => self.settings(&config)?,
            Settings::Doctor => self.settings(&config).map_err(|error| {
                if error.contains("anneal.toml") {
                    format!("{error}. Run `anneal toolchain doctor` to diagnose the workspace configuration.")
                } else {
                    error
                }
            })?,
            Settings::Default => settings::Resolved::default(),
        };
        let mut opts = build_exec_options(self.args, &resolved)?;
        opts.json = self.json;
        Ok((config, opts))
    }
}
