//! Hermetic, deterministic source-tree transform rules: `patch_tree`,
//! `overlay_tree`, and `subtree`.
//!
//! Each rule consumes a single upstream `ArtifactKind::Tree` provider (for
//! example from `http_archive` or another source-tree transform), applies one
//! declarative, sandboxed transformation using declared Nix toolchains
//! (`python` and, for `patch_tree`, `git`), and exposes one immutable
//! `ArtifactKind::Tree` provider.
//!
//! Security & determinism invariants:
//! - Sealed, network-denied, platform-independent, configuration-invariant,
//!   `CachePolicy::Deterministic` actions.
//! - Runs Python in isolated mode (`-I -S -B`) with no shell (`sh -c`) and no
//!   host project code.
//! - Copies inputs into a private scratch directory (never mutating read-only
//!   CAS hardlinks or source inputs).
//! - Strips upstream `.git` entries at every depth and forbids `.git`
//!   references in `subdir`, `files`, `out_dir`, and patches.
//! - Isolates `git apply` with `--no-index --no-cached --no-unsafe-paths
//!   --no-3way --no-reject --no-allow-empty`, `GIT_CEILING_DIRECTORIES`,
//!   `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`,
//!   `GIT_CONFIG_SYSTEM=/dev/null`, `GIT_ATTR_NOSYSTEM=1`, and explicit safe
//!   `-c` overrides so untrusted inputs or host repositories cannot execute
//!   hooks, filters, or ambient git config.
//! - Rejects path traversal, absolute paths, escaping/absolute symlinks
//!   (including multi-hop symlink chains and loops), and writing or traversing
//!   through source symlinks.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anneal_action::{Action, ActionBuilder, ArtifactKind, CachePolicy, InputSource};
use serde::Serialize;

use crate::attrs::AttrError;
use crate::context::RuleContext;
use crate::providers::{Artifact, ArtifactSource, FileSet, ProviderSet};
use crate::rule::{Analysis, Rule, RuleError};
use crate::schema::{AttrSchema, AttrType};
use crate::toolchain::resolve_executable;

const DRIVER_PY: &str = include_str!("source_tree/driver.py");

const STAGING_ROOT: &str = ".anneal-source-tree";
const STAGED_SRC_PATH: &str = ".anneal-source-tree/src";

const PATCH_TREE_SCHEMA: &[AttrSchema] = &[
    AttrSchema::required("src", AttrType::Label),
    AttrSchema::required("patches", AttrType::StringList),
    AttrSchema::optional("out_dir", AttrType::String),
];

const OVERLAY_TREE_SCHEMA: &[AttrSchema] = &[
    AttrSchema::required("src", AttrType::Label),
    AttrSchema::required("files", AttrType::Dict),
    AttrSchema::optional("out_dir", AttrType::String),
];

const SUBTREE_SCHEMA: &[AttrSchema] = &[
    AttrSchema::required("src", AttrType::Label),
    AttrSchema::required("subdir", AttrType::String),
    AttrSchema::optional("out_dir", AttrType::String),
];

#[derive(Serialize)]
struct PatchEntrySpec {
    staged: String,
    display: String,
}

#[derive(Serialize)]
struct PatchTreeSpec {
    out_dir: String,
    git_bin: String,
    patches: Vec<PatchEntrySpec>,
}

#[derive(Serialize)]
struct OverlayEntrySpec {
    dest: String,
    staged: String,
}

#[derive(Serialize)]
struct OverlayTreeSpec {
    out_dir: String,
    files: Vec<OverlayEntrySpec>,
}

#[derive(Serialize)]
struct SubtreeSpec {
    out_dir: String,
    subdir: String,
}

/// `patch_tree(name, src, patches, out_dir?)` — apply one or more package-relative
/// patch files in order to an upstream single-tree provider and emit a new
/// immutable `Tree`.
pub struct PatchTree;

impl Rule for PatchTree {
    fn kind(&self) -> &'static str {
        "patch_tree"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        PATCH_TREE_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let src_tree = resolve_single_tree_src(ctx, self.kind())?;
        let out_dir = resolve_out_dir(ctx, self.kind())?;
        let patches = ctx.attrs().string_list("patches")?;
        if patches.is_empty() {
            return Err(RuleError::Message(
                "patch_tree: `patches` must contain at least one patch path".to_owned(),
            ));
        }

        let (python, python_bin) = resolve_executable(ctx, "python", "python3")?;
        let (git, git_bin) = resolve_executable(ctx, "git", "git")?;

        let mut staged_patches = Vec::with_capacity(patches.len());
        let mut patch_inputs = Vec::with_capacity(patches.len());
        for (idx, patch_rel) in patches.iter().enumerate() {
            validate_package_source_path(patch_rel, self.kind(), "patches")?;
            let artifact = ctx.source_artifact(Path::new(patch_rel))?;
            let ArtifactSource::Source(digest) = artifact.source else {
                unreachable!("source_artifact yields a Source");
            };
            let staged = format!("{STAGING_ROOT}/patches/{idx:04}.patch");
            let input_name = format!("patch_{idx:04}");
            patch_inputs.push((input_name, PathBuf::from(&staged), digest));
            staged_patches.push(PatchEntrySpec {
                staged,
                display: patch_rel.clone(),
            });
        }

        let spec = PatchTreeSpec {
            out_dir: out_dir.clone(),
            git_bin,
            patches: staged_patches,
        };
        let spec_json = serialize_spec(self.kind(), &spec)?;

        let action_id = format!("patch_tree {}", ctx.label());
        let mut builder = build_base_action(
            action_id.clone(),
            python_bin,
            "patch_tree",
            spec_json,
            python,
            &src_tree,
            &out_dir,
            ctx,
        )
        .toolchain(git);

        for (name, path, digest) in patch_inputs {
            builder = builder.source_input(name, path, digest);
        }

        finalize_analysis(builder, action_id, out_dir)
    }
}

/// `overlay_tree(name, src, files, out_dir?)` — overlay package-relative source
/// files onto destination paths in an upstream single-tree provider and emit a
/// new immutable `Tree`.
pub struct OverlayTree;

impl Rule for OverlayTree {
    fn kind(&self) -> &'static str {
        "overlay_tree"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        OVERLAY_TREE_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let src_tree = resolve_single_tree_src(ctx, self.kind())?;
        let out_dir = resolve_out_dir(ctx, self.kind())?;

        if ctx.attrs().get("files").is_none() {
            return Err(RuleError::Attr(AttrError::Missing("files".to_owned())));
        }
        let files_map = ctx.attrs().string_map_opt("files")?;
        if files_map.is_empty() {
            return Err(RuleError::Message(
                "overlay_tree: `files` must contain at least one `dest: source` entry".to_owned(),
            ));
        }

        let mut normalized_entries: Vec<(String, String)> = Vec::with_capacity(files_map.len());
        let mut seen_dests: BTreeSet<String> = BTreeSet::new();
        for (raw_dest, src_rel) in &files_map {
            let dest = validate_clean_rel_path(raw_dest, self.kind(), "files", false)?;
            if !seen_dests.insert(dest.clone()) {
                return Err(RuleError::Message(format!(
                    "overlay_tree: duplicate destination `{dest}` in `files`"
                )));
            }
            validate_package_source_path(src_rel, self.kind(), "files")?;
            normalized_entries.push((dest, src_rel.clone()));
        }
        normalized_entries.sort_by(|a, b| a.0.cmp(&b.0));
        check_overlay_conflicts(&normalized_entries)?;

        let (python, python_bin) = resolve_executable(ctx, "python", "python3")?;

        let mut staged_entries = Vec::with_capacity(normalized_entries.len());
        let mut file_inputs = Vec::with_capacity(normalized_entries.len());
        for (idx, (dest, src_rel)) in normalized_entries.into_iter().enumerate() {
            let artifact = ctx.source_artifact(Path::new(&src_rel))?;
            let ArtifactSource::Source(digest) = artifact.source else {
                unreachable!("source_artifact yields a Source");
            };
            let staged = format!("{STAGING_ROOT}/overlay/{idx:04}");
            let input_name = format!("overlay_{idx:04}");
            file_inputs.push((input_name, PathBuf::from(&staged), digest));
            staged_entries.push(OverlayEntrySpec { dest, staged });
        }

        let spec = OverlayTreeSpec {
            out_dir: out_dir.clone(),
            files: staged_entries,
        };
        let spec_json = serialize_spec(self.kind(), &spec)?;

        let action_id = format!("overlay_tree {}", ctx.label());
        let mut builder = build_base_action(
            action_id.clone(),
            python_bin,
            "overlay_tree",
            spec_json,
            python,
            &src_tree,
            &out_dir,
            ctx,
        );

        for (name, path, digest) in file_inputs {
            builder = builder.source_input(name, path, digest);
        }

        finalize_analysis(builder, action_id, out_dir)
    }
}

/// `subtree(name, src, subdir, out_dir?)` — extract a clean subdirectory from
/// an upstream single-tree provider as a new immutable `Tree`.
pub struct Subtree;

impl Rule for Subtree {
    fn kind(&self) -> &'static str {
        "subtree"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        SUBTREE_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let src_tree = resolve_single_tree_src(ctx, self.kind())?;
        let out_dir = resolve_out_dir(ctx, self.kind())?;
        let raw_subdir = ctx.attrs().string("subdir")?;
        let subdir = validate_clean_rel_path(raw_subdir, self.kind(), "subdir", true)?;

        let (python, python_bin) = resolve_executable(ctx, "python", "python3")?;

        let spec = SubtreeSpec {
            out_dir: out_dir.clone(),
            subdir,
        };
        let spec_json = serialize_spec(self.kind(), &spec)?;

        let action_id = format!("subtree {}", ctx.label());
        let builder = build_base_action(
            action_id.clone(),
            python_bin,
            "subtree",
            spec_json,
            python,
            &src_tree,
            &out_dir,
            ctx,
        );

        finalize_analysis(builder, action_id, out_dir)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_base_action(
    action_id: String,
    python_bin: String,
    mode: &str,
    spec_json: String,
    python: anneal_action::Toolchain,
    src_tree: &Artifact,
    out_dir: &str,
    ctx: &RuleContext,
) -> ActionBuilder {
    let command = vec![
        python_bin,
        "-I".to_owned(),
        "-S".to_owned(),
        "-B".to_owned(),
        "-c".to_owned(),
        DRIVER_PY.to_owned(),
        mode.to_owned(),
        spec_json,
    ];
    let builder = Action::builder(action_id, command)
        .toolchain(python)
        .env("PYTHONNOUSERSITE", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONHASHSEED", "0")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .output_tree(out_dir.to_owned(), PathBuf::from(out_dir))
        .platform_independent()
        .configured(ctx.config().clone(), Vec::new())
        .cache_policy(CachePolicy::Deterministic);
    attach_src_tree(builder, src_tree)
}

fn attach_src_tree(builder: ActionBuilder, src: &Artifact) -> ActionBuilder {
    let staged_src = PathBuf::from(STAGED_SRC_PATH);
    match &src.source {
        ArtifactSource::Output { action, name } => {
            builder.dependency_tree_input("src_tree", staged_src, action.clone(), name.clone())
        }
        ArtifactSource::Source(digest) => {
            builder.data_tree_input("src_tree", staged_src, InputSource::Blob(*digest))
        }
    }
}

fn finalize_analysis(
    builder: ActionBuilder,
    action_id: String,
    out_dir: String,
) -> Result<Analysis, RuleError> {
    let action = builder.try_build()?;
    Ok(Analysis {
        actions: vec![action],
        providers: ProviderSet {
            files: Some(FileSet {
                files: vec![Artifact {
                    path: PathBuf::from(&out_dir),
                    source: ArtifactSource::Output {
                        action: action_id,
                        name: out_dir,
                    },
                    kind: ArtifactKind::Tree,
                }],
            }),
            ..Default::default()
        },
    })
}

fn serialize_spec<T: Serialize>(rule_name: &str, spec: &T) -> Result<String, RuleError> {
    serde_json::to_string(spec).map_err(|e| {
        RuleError::Message(format!("{rule_name}: failed to encode transform spec: {e}"))
    })
}

fn resolve_single_tree_src(ctx: &RuleContext, rule_name: &str) -> Result<Artifact, RuleError> {
    let src_label = ctx.attrs().label("src")?;
    let dep = ctx
        .deps()
        .iter()
        .find(|d| d.label == *src_label)
        .ok_or_else(|| {
            RuleError::Message(format!(
                "{rule_name}: `src` dependency {src_label} was not resolved"
            ))
        })?;
    let files = dep
        .providers
        .files
        .as_ref()
        .map(|fs| fs.files.as_slice())
        .unwrap_or(&[]);
    match files {
        [one] if one.kind == ArtifactKind::Tree => Ok(one.clone()),
        [one] => Err(RuleError::Message(format!(
            "{rule_name}: `src` {src_label} must provide a single Tree artifact, got {:?} (`{}`)",
            one.kind,
            one.path.display()
        ))),
        [] => Err(RuleError::Message(format!(
            "{rule_name}: `src` {src_label} provides no artifacts (expected a single Tree)"
        ))),
        many => Err(RuleError::Message(format!(
            "{rule_name}: `src` {src_label} provides {} artifacts (expected a single Tree)",
            many.len()
        ))),
    }
}

fn resolve_out_dir(ctx: &RuleContext, rule_name: &str) -> Result<String, RuleError> {
    let raw = match ctx.attrs().string_opt("out_dir")? {
        Some(dir) => dir,
        None => ctx.label().target(),
    };
    let normalized = validate_clean_rel_path(raw, rule_name, "out_dir", false)?;
    if normalized == STAGING_ROOT || normalized.starts_with(&format!("{STAGING_ROOT}/")) {
        return Err(RuleError::Message(format!(
            "{rule_name}: `out_dir` `{raw}` uses reserved staging prefix `{STAGING_ROOT}`"
        )));
    }
    Ok(normalized)
}

fn validate_clean_rel_path(
    raw: &str,
    rule_name: &str,
    attr_name: &str,
    allow_trailing_slash: bool,
) -> Result<String, RuleError> {
    if raw.is_empty() {
        return Err(RuleError::Message(format!(
            "{rule_name}: `{attr_name}` path must not be empty"
        )));
    }
    if raw.contains('\0') || raw.contains('\\') {
        return Err(RuleError::Message(format!(
            "{rule_name}: `{attr_name}` path `{raw}` contains forbidden characters"
        )));
    }
    if raw.starts_with('/') {
        return Err(RuleError::Message(format!(
            "{rule_name}: `{attr_name}` path `{raw}` must be a relative path"
        )));
    }
    let trimmed = if allow_trailing_slash {
        let stripped = raw.strip_suffix('/').unwrap_or(raw);
        if stripped.is_empty() || stripped.ends_with('/') {
            return Err(RuleError::Message(format!(
                "{rule_name}: `{attr_name}` path `{raw}` must be a clean relative path"
            )));
        }
        stripped
    } else {
        if raw.ends_with('/') {
            return Err(RuleError::Message(format!(
                "{rule_name}: `{attr_name}` path `{raw}` must not end with `/`"
            )));
        }
        raw
    };

    let mut segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(RuleError::Message(format!(
                "{rule_name}: `{attr_name}` path `{raw}` must be a clean relative path"
            )));
        }
        if seg.eq_ignore_ascii_case(".git") {
            return Err(RuleError::Message(format!(
                "{rule_name}: `{attr_name}` path `{raw}` must not reference `.git`"
            )));
        }
        segments.push(seg);
    }
    Ok(segments.join("/"))
}

fn validate_package_source_path(
    raw: &str,
    rule_name: &str,
    attr_name: &str,
) -> Result<(), RuleError> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') {
        return Err(RuleError::Message(format!(
            "{rule_name}: `{attr_name}` source path `{raw}` must be a clean package-relative path"
        )));
    }
    if raw.starts_with('/') || raw.ends_with('/') {
        return Err(RuleError::Message(format!(
            "{rule_name}: `{attr_name}` source path `{raw}` must be a clean package-relative path"
        )));
    }
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(RuleError::Message(format!(
                "{rule_name}: `{attr_name}` source path `{raw}` must be a clean package-relative path"
            )));
        }
        if seg.eq_ignore_ascii_case(".git") {
            return Err(RuleError::Message(format!(
                "{rule_name}: `{attr_name}` source path `{raw}` must not reference `.git`"
            )));
        }
    }
    Ok(())
}

fn check_overlay_conflicts(entries: &[(String, String)]) -> Result<(), RuleError> {
    let mut files: BTreeSet<&str> = BTreeSet::new();
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    for (dest, _) in entries {
        if dirs.contains(dest) {
            return Err(RuleError::Message(format!(
                "overlay_tree: destination `{dest}` conflicts with nested file under `{dest}/`"
            )));
        }
        let mut prefix = String::new();
        let parts: Vec<&str> = dest.split('/').collect();
        for seg in &parts[..parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            if files.contains(prefix.as_str()) {
                return Err(RuleError::Message(format!(
                    "overlay_tree: destination `{dest}` conflicts with file `{prefix}`"
                )));
            }
            dirs.insert(prefix.clone());
        }
        files.insert(dest.as_str());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{check_overlay_conflicts, validate_clean_rel_path};

    #[test]
    fn clean_rel_path_rejects_traversal_absolute_and_git() {
        assert_eq!(
            validate_clean_rel_path("services/backend", "subtree", "subdir", true).unwrap(),
            "services/backend"
        );
        assert_eq!(
            validate_clean_rel_path("services/backend/", "subtree", "subdir", true).unwrap(),
            "services/backend"
        );
        assert!(validate_clean_rel_path("", "subtree", "subdir", true).is_err());
        assert!(validate_clean_rel_path(".", "subtree", "subdir", true).is_err());
        assert!(validate_clean_rel_path("..", "subtree", "subdir", true).is_err());
        assert!(validate_clean_rel_path("../escape", "subtree", "subdir", true).is_err());
        assert!(validate_clean_rel_path("a/../b", "subtree", "subdir", true).is_err());
        assert!(validate_clean_rel_path("/etc/passwd", "subtree", "subdir", true).is_err());
        assert!(validate_clean_rel_path("a//b", "subtree", "subdir", true).is_err());
        assert!(validate_clean_rel_path("a\\b", "subtree", "subdir", true).is_err());
        assert!(validate_clean_rel_path(".git", "subtree", "subdir", true).is_err());
        assert!(
            validate_clean_rel_path("sub/.GIT/config", "overlay_tree", "files", false).is_err()
        );
        assert!(validate_clean_rel_path("dir/", "overlay_tree", "files", false).is_err());
    }

    #[test]
    fn overlay_conflicts_catch_file_dir_overlap_even_with_hyphens() {
        let entries = vec![
            ("a/b".to_owned(), "f1".to_owned()),
            ("a/b-extra".to_owned(), "f2".to_owned()),
            ("a/b/c".to_owned(), "f3".to_owned()),
        ];
        assert!(check_overlay_conflicts(&entries).is_err());

        let clean = vec![
            ("a/b-extra".to_owned(), "f2".to_owned()),
            ("a/b/c".to_owned(), "f3".to_owned()),
        ];
        assert!(check_overlay_conflicts(&clean).is_ok());
    }
}
