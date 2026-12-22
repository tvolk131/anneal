//! `anneal-rules` — the [`Rule`] trait and the first-party rules.
//!
//! This crate *is* the system/rule boundary (§5.3): "system provides policy; rules
//! provide mechanism." The narrow interface is [`Rule::analyze`], which maps a
//! target's attributes, configuration, and dependency providers to a set of
//! [`anneal_action::Action`]s plus the typed [`ProviderSet`] it exposes to dependents
//! (§5.2).
//!
//! The system side hands the rule a [`RuleContext`]: typed attribute access,
//! the [`Configuration`], the providers of already-analyzed dependencies, and a
//! source-file resolver that reads files into the CAS. The rule decides *what*
//! command to run; the system (the kernel in `anneal-exec`) decides *how* it runs.
//!
//! [`Configuration`]: anneal_core::Configuration
//!
//! # Milestone 1 scope
//!
//! Three rules: [`rules::FileGroup`], [`rules::Alias`], [`rules::GenRule`]. `genrule`
//! consumes **resolved** source files (paths on disk, and `filegroup` providers) and
//! emits one [`anneal_action::Action`]. Consuming the *produced* outputs of another
//! action as inputs (the genrule→genrule action graph) needs post-execution digest
//! threading and arrives with `anneal-analysis`. Per-rule axis interpretation (§13.6)
//! is also deferred — `genrule` is configuration-invariant for now.

mod attrs;
mod axis;
mod cargo_workspace;
mod context;
mod diagnostics;
mod http;
mod nickel_eval;
mod npm_workspace;
mod oci;
mod pkg;
mod pnpm_workspace;
mod providers;
mod python_workspace;
mod repository;
mod rule;
mod rules;
mod schema;
mod service;
mod source_tree;
/// Typed persistent state (DESIGN.md §2.1/§2.5/§2.6, Appendix A ruling 4): the
/// state taxonomy grown in place out of the snapshot mechanics.
mod state;
mod toolchain;

pub use attrs::{AttrError, AttrValue, Attrs};
pub use axis::{configure_axis_action, AxisFlagMap, AxisLowering, FlagSink};
pub use cargo_workspace::CargoWorkspace;
pub use context::{
    CargoTestOptions, ResolvedDep, RuleContext, SourcePathRecorder, StateRegistry, TestContext,
};
pub use diagnostics::{start_rule_timings, take_rule_timings, RuleTiming};
pub use http::{HttpArchive, HttpFile};
pub use nickel_eval::NickelEval;
pub use npm_workspace::NpmWorkspace;
pub use oci::OciImage;
pub use pkg::TarPkg;
pub use pnpm_workspace::PnpmWorkspace;
pub use providers::{Artifact, ArtifactSource, FileSet, ProviderSet};
pub use python_workspace::PythonWorkspace;
pub use repository::GitRepository;
pub use repository::GithubRepository;
pub use rule::{Analysis, Rule, RuleError};
pub use rules::{builtin_rules, Alias, CommandTest, FileGroup, GenRule, RuleRegistry};
pub use schema::{AttrSchema, AttrType};
pub use service::{BrowserTest, Service};
pub use source_tree::OverlayTree;
pub use source_tree::PatchTree;
pub use source_tree::Subtree;
pub use state::{
    Attestation, Concurrency, PersistentStateDecl, StateActionExt, StateHandle, StateKind,
};
pub use toolchain::provision_toolchain;
