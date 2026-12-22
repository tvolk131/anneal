//! Pinned upstream source resolution for `anneal scenario`.
//!
//! Only two source mechanisms are permitted:
//! 1. Approved Anneal source targets (`http_archive`, `github_repository`,
//!    `http_file`, `tar_pkg`, plus `alias` to those) built via the current
//!    `anneal` binary subprocess (`build //pkg:label --out ...` for file
//!    archives, or `build` + `outputs` + safe CAS tree materialization for tree
//!    targets).
//! 2. Digest-pinned local `.tar` / `.tar.gz` archive fixtures verified by exact
//!    SHA-256 before extraction.
//!
//! Arbitrary `git clone` URLs, unpinned archives, and arbitrary rule kinds
//! (`genrule`, `command_test`, etc.) are rejected.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anneal_core::{Digest, Label};
use anneal_loader::{load_closure, TargetGraph};
use anneal_query::interpret::{self, AliasError};
use anneal_rules::builtin_rules;
use anneal_store::Store;
use serde_json::Value;

use super::safety::{
    self, extract_tar_archive_safely, materialize_tree_safely, resolve_host_path, source_build_env,
    validate_anneal_toml_policy, validate_strip_prefix, ExtractStats,
};
use super::spec::SourceSpec;

const APPROVED_SOURCE_RULES: &[&str] = &[
    "http_archive",
    "github_repository",
    "git_repository",
    "overlay_tree",
    "patch_tree",
    "subtree",
    "http_file",
    "tar_pkg",
];

const APPROVED_CLOSURE_RULES: &[&str] = &[
    "http_archive",
    "github_repository",
    "git_repository",
    "overlay_tree",
    "patch_tree",
    "subtree",
    "http_file",
    "tar_pkg",
    "filegroup",
    "alias",
];

/// Materialize a pinned `SourceSpec` safely into an empty directory `dest`.
pub fn materialize_source(
    host_root: &Path,
    source_name: &str,
    spec: &SourceSpec,
    anneal_bin: &super::ScenarioBinary,
    source_store_dir: &Path,
    staging_dir: &Path,
    dest: &Path,
) -> Result<ExtractStats, String> {
    let strip_prefix = spec
        .strip_prefix
        .as_deref()
        .map(validate_strip_prefix)
        .transpose()?;

    if let Some(archive_rel) = spec.archive.as_deref() {
        let archive_path = resolve_host_path(host_root, archive_rel, false)
            .map_err(|e| format!("source {source_name:?}: {e}"))?;
        let sha256 = spec
            .sha256
            .as_deref()
            .ok_or_else(|| format!("source {source_name:?}: `archive` requires `sha256`"))?;
        return extract_tar_archive_safely(
            &archive_path,
            Some(sha256),
            strip_prefix.as_deref(),
            dest,
        )
        .map_err(|e| format!("source {source_name:?}: {e}"));
    }

    let target_str = spec
        .target
        .as_deref()
        .ok_or_else(|| format!("source {source_name:?}: missing `target` or `archive`"))?;
    materialize_target_source(
        host_root,
        source_name,
        target_str,
        spec.workspace.as_deref(),
        spec.sha256.as_deref(),
        strip_prefix.as_deref(),
        anneal_bin,
        source_store_dir,
        staging_dir,
        dest,
    )
}

#[allow(clippy::too_many_arguments)]
fn materialize_target_source(
    host_root: &Path,
    source_name: &str,
    target_str: &str,
    workspace_rel: Option<&str>,
    expected_sha256: Option<&str>,
    strip_prefix: Option<&Path>,
    anneal_bin: &super::ScenarioBinary,
    source_store_dir: &Path,
    staging_dir: &Path,
    dest: &Path,
) -> Result<ExtractStats, String> {
    let source_workspace = match workspace_rel {
        Some(rel) => resolve_host_path(host_root, rel, true)
            .map_err(|e| format!("source {source_name:?} workspace: {e}"))?,
        None => host_root.to_path_buf(),
    };
    validate_anneal_toml_policy(&source_workspace)
        .map_err(|e| format!("source {source_name:?}: {e}"))?;

    let label = Label::parse(target_str)
        .map_err(|e| format!("source {source_name:?}: invalid target {target_str:?}: {e}"))?;
    if label.subtarget().is_some() {
        return Err(format!(
            "source {source_name:?}: subtarget labels are not supported for source targets ({target_str})"
        ));
    }

    let registry = builtin_rules();
    let graph = load_closure(&source_workspace, &label, &registry)
        .map_err(|e| format!("source {source_name:?}: loading target {label}: {e}"))?;
    let actual_label =
        resolve_alias(&graph, &label).map_err(|e| format!("source {source_name:?}: {e}"))?;
    let decl = graph
        .get(&actual_label)
        .ok_or_else(|| format!("source {source_name:?}: target {actual_label} not found"))?;

    if !APPROVED_SOURCE_RULES.contains(&decl.kind.as_str()) {
        return Err(format!(
            "source {source_name:?}: target {label} resolves to unapproved rule kind {:?}; \
             only {} are permitted as scenario sources",
            decl.kind,
            APPROVED_SOURCE_RULES.join(", ")
        ));
    }
    for dep in graph.targets() {
        if !APPROVED_CLOSURE_RULES.contains(&dep.kind.as_str()) {
            return Err(format!(
                "source {source_name:?}: dependency {} has unapproved rule kind {:?}; \
                 scenario source closures may only use {}",
                dep.label,
                dep.kind,
                APPROVED_CLOSURE_RULES.join(", ")
            ));
        }
    }

    let env = source_build_env(Some(source_store_dir));
    let label_str = label.to_string();

    if matches!(decl.kind.as_str(), "http_file" | "tar_pkg") {
        let exported = staging_dir.join(format!("{source_name}-archive.bin"));
        run_source_anneal(
            anneal_bin,
            &source_workspace,
            source_store_dir,
            &env,
            &[
                "build",
                &label_str,
                "--out",
                exported.to_str().ok_or("non-UTF-8 staging archive path")?,
                "--json",
            ],
        )
        .map_err(|e| format!("source {source_name:?}: building {label_str}: {e}"))?;

        return extract_tar_archive_safely(&exported, expected_sha256, strip_prefix, dest)
            .map_err(|e| format!("source {source_name:?}: extracting {label_str}: {e}"));
    }

    // Tree-producing approved targets (`http_archive`, `github_repository`).
    run_source_anneal(
        anneal_bin,
        &source_workspace,
        source_store_dir,
        &env,
        &["build", &label_str, "--json"],
    )
    .map_err(|e| format!("source {source_name:?}: building {label_str}: {e}"))?;

    let outputs_raw = run_source_anneal(
        anneal_bin,
        &source_workspace,
        source_store_dir,
        &env,
        &["outputs", &label_str, "--json"],
    )
    .map_err(|e| format!("source {source_name:?}: inspecting outputs of {label_str}: {e}"))?;

    let outputs_json: Value = serde_json::from_str(&outputs_raw).map_err(|e| {
        format!("source {source_name:?}: parsing outputs JSON for {label_str}: {e}")
    })?;
    let items = outputs_json["outputs"]
        .as_array()
        .ok_or_else(|| format!("source {source_name:?}: missing outputs array for {label_str}"))?;
    let [item] = items.as_slice() else {
        return Err(format!(
            "source {source_name:?}: expected 1 output from {label_str}, got {}",
            items.len()
        ));
    };
    let kind = item["kind"].as_str().unwrap_or_default();
    if kind == "file" {
        let exported = staging_dir.join(format!("{source_name}-archive.bin"));
        run_source_anneal(
            anneal_bin,
            &source_workspace,
            source_store_dir,
            &env,
            &[
                "build",
                &label_str,
                "--out",
                exported.to_str().ok_or("non-UTF-8 staging archive path")?,
                "--json",
            ],
        )
        .map_err(|e| format!("source {source_name:?}: exporting {label_str}: {e}"))?;
        return extract_tar_archive_safely(&exported, expected_sha256, strip_prefix, dest)
            .map_err(|e| format!("source {source_name:?}: extracting {label_str}: {e}"));
    }
    if kind != "tree" {
        return Err(format!(
            "source {source_name:?}: unsupported output kind {kind:?} from {label_str}"
        ));
    }
    let digest_hex = item["digest"]
        .as_str()
        .ok_or_else(|| format!("source {source_name:?}: missing output digest for {label_str}"))?;
    let digest = Digest::from_hex(digest_hex)
        .map_err(|e| format!("source {source_name:?}: invalid tree digest {digest_hex:?}: {e}"))?;
    if let Some(expected) = expected_sha256 {
        let expected_d = Digest::from_hex(expected)
            .map_err(|e| format!("source {source_name:?}: invalid sha256 {expected:?}: {e}"))?;
        if digest != expected_d {
            return Err(format!(
                "source {source_name:?}: tree digest mismatch: expected {}, got {}",
                expected_d.to_hex(),
                digest.to_hex()
            ));
        }
    }

    let store = Store::open_split(source_store_dir, source_workspace.join(".anneal/local"))
        .map_err(|e| format!("source {source_name:?}: opening store: {e}"))?;
    materialize_tree_safely(&store, &digest, strip_prefix, dest)
        .map_err(|e| format!("source {source_name:?}: materializing tree {label_str}: {e}"))
}

/// Follow aliases to the label a source materializes. A label that is not
/// declared is returned as-is so the caller reports it as not found.
fn resolve_alias(graph: &TargetGraph, requested: &Label) -> Result<Label, String> {
    match interpret::resolve(graph, requested) {
        Ok(resolved) => Ok(resolved.label),
        Err(AliasError::Missing { label }) => Ok(label),
        Err(AliasError::Cycle { alias }) => Err(format!("alias cycle detected at {alias}")),
        Err(AliasError::NoActual { alias }) => Err(format!("alias {alias} has no target")),
        Err(e @ AliasError::ConflictingSubtarget { .. }) => Err(e.to_string()),
    }
}

fn run_source_anneal(
    anneal_bin: &super::ScenarioBinary,
    workspace: &Path,
    store_dir: &Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    args: &[&str],
) -> Result<String, String> {
    let out = anneal_bin
        .command()
        .envs(env.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())))
        .current_dir(workspace)
        .arg("--workspace-root")
        .arg(workspace)
        .arg("--store-dir")
        .arg(store_dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("spawning {}: {e}", anneal_bin.path.display()))?;

    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        let msg = serde_json::from_str::<Value>(&stdout)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| {
                let tail_err = stderr.trim();
                let tail_out = stdout.trim();
                if !tail_err.is_empty() {
                    tail_err.to_owned()
                } else {
                    tail_out.to_owned()
                }
            });
        return Err(format!(
            "anneal {} failed (exit {:?}): {msg}",
            args.join(" "),
            out.status.code()
        ));
    }
    Ok(stdout)
}

/// Remove all entries inside `repo` EXCEPT `.git` and `.anneal` so source swaps
/// retain isolated Git history and Anneal local state across steps.
pub fn clear_workspace_preserving_git_and_anneal(repo: &Path) -> Result<(), String> {
    for entry in
        std::fs::read_dir(repo).map_err(|e| format!("reading workspace {}: {e}", repo.display()))?
    {
        let entry = entry.map_err(|e| format!("reading workspace entry: {e}"))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.eq_ignore_ascii_case(".git") || name_str.eq_ignore_ascii_case(".anneal") {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("stat {}: {e}", path.display()))?;
        if meta.file_type().is_dir() {
            std::fs::remove_dir_all(&path)
                .map_err(|e| format!("removing dir {}: {e}", path.display()))?;
        } else {
            std::fs::remove_file(&path)
                .map_err(|e| format!("removing file {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

/// Move/copy all files from a validated staging directory into `repo`.
pub fn overlay_staged_tree(stage: &Path, repo: &Path) -> Result<(), String> {
    copy_stage_recursive(stage, stage, repo)
}

fn copy_stage_recursive(stage_root: &Path, cur_src: &Path, cur_dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(cur_dest)
        .map_err(|e| format!("creating {}: {e}", cur_dest.display()))?;
    for entry in std::fs::read_dir(cur_src)
        .map_err(|e| format!("reading stage {}: {e}", cur_src.display()))?
    {
        let entry = entry.map_err(|e| format!("reading stage entry: {e}"))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.eq_ignore_ascii_case(".git") || name_str.eq_ignore_ascii_case(".anneal") {
            return Err(format!(
                "staged source unexpectedly contains forbidden entry {name_str:?}"
            ));
        }
        let src_path = entry.path();
        let rel = src_path.strip_prefix(stage_root).unwrap_or(&src_path);
        safety::ensure_no_symlink_components(cur_dest, Path::new(&name))?;
        let dest_path = cur_dest.join(&name);
        let meta = std::fs::symlink_metadata(&src_path)
            .map_err(|e| format!("stat {}: {e}", src_path.display()))?;
        if meta.file_type().is_dir() {
            copy_stage_recursive(stage_root, &src_path, &dest_path)?;
        } else if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&src_path)
                .map_err(|e| format!("read_link {}: {e}", src_path.display()))?;
            let target_str = target
                .to_str()
                .ok_or_else(|| format!("non-UTF-8 symlink target in {}", rel.display()))?;
            safety::validate_symlink_target(rel, target_str)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(target_str, &dest_path)
                .map_err(|e| format!("creating symlink {}: {e}", dest_path.display()))?;
        } else if meta.file_type().is_file() {
            std::fs::copy(&src_path, &dest_path)
                .map_err(|e| format!("copying {}: {e}", rel.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let perm = if meta.permissions().mode() & 0o111 != 0 {
                    0o755
                } else {
                    0o644
                };
                std::fs::set_permissions(&dest_path, std::fs::Permissions::from_mode(perm))
                    .map_err(|e| format!("chmod {}: {e}", rel.display()))?;
            }
        }
    }
    Ok(())
}

/// Snapshot a list of validated relative paths from `repo` into `backup_dir` before a swap.
pub fn backup_preserved_paths(
    repo: &Path,
    paths: &[String],
    backup_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    let mut saved = Vec::new();
    for raw in paths {
        let rel = safety::validate_workspace_rel_path(raw)?;
        safety::ensure_no_symlink_components(repo, &rel)?;
        let src = repo.join(&rel);
        let meta = std::fs::symlink_metadata(&src).map_err(|e| {
            format!(
                "preserve_paths entry {} missing in workspace: {e}",
                rel.display()
            )
        })?;
        if !meta.file_type().is_file() {
            return Err(format!(
                "preserve_paths entry {} must be a regular file",
                rel.display()
            ));
        }
        let dst = backup_dir.join(&rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("creating backup dir for {}: {e}", rel.display()))?;
        }
        std::fs::copy(&src, &dst).map_err(|e| format!("backing up {}: {e}", rel.display()))?;
        saved.push(rel);
    }
    Ok(saved)
}

/// Restore previously backed up `preserve_paths` into `repo`.
pub fn restore_preserved_paths(
    backup_dir: &Path,
    saved: &[PathBuf],
    repo: &Path,
) -> Result<(), String> {
    for rel in saved {
        safety::ensure_no_symlink_components(repo, rel)?;
        let src = backup_dir.join(rel);
        let dst = repo.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("creating parent for {}: {e}", rel.display()))?;
        }
        std::fs::copy(&src, &dst)
            .map_err(|e| format!("restoring preserved path {}: {e}", rel.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_loader::load_package_str;

    #[test]
    fn source_aliases_keep_their_diagnostics() {
        let graph = load_package_str(
            "src",
            "src/BUILD",
            r#"
http_file(name = "dl", url = "https://example.com/a", sha256 = "0000000000000000000000000000000000000000000000000000000000000000")
alias(name = "a", actual = "//src:b")
alias(name = "b", actual = "//src:dl")
alias(name = "x", actual = "//src:y")
alias(name = "y", actual = "//src:x")
"#,
            &builtin_rules(),
        )
        .unwrap();
        let label = |s: &str| Label::parse(s).unwrap();
        assert_eq!(
            resolve_alias(&graph, &label("//src:a")),
            Ok(label("//src:dl"))
        );
        assert_eq!(
            resolve_alias(&graph, &label("//src:missing")),
            Ok(label("//src:missing"))
        );
        assert_eq!(
            resolve_alias(&graph, &label("//src:x")),
            Err("alias cycle detected at //src:x".to_owned())
        );
    }
}
