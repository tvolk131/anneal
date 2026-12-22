//! `tar_pkg`: reproducible release archive packaging rule.
//!
//! Collects `srcs` and upstream `deps` (`File`, `Executable`, and `Tree`
//! providers — e.g. compiled binaries from `cargo_workspace`, built assets from
//! `pnpm_workspace`, generated configs from `nickel_eval`, or extracted
//! `http_archive` trees) into a deterministic `.tar` or `.tar.gz` archive:
//!
//! - Inputs are path-normalized, sorted, deduplicated, and checked for
//!   conflicting destination paths at analysis time.
//! - Staging runs with `umask 0022`, `TZ=UTC`, `LC_ALL=C`, `COPYFILE_DISABLE=1`,
//!   symlink-preserving tree copies (`cp -RP`), and canonical permissions
//!   (`0755` directories and user-executable files, `0644` non-executable
//!   regular files; symlinks preserved untouched).
//! - Both GNU `tar` and BSD `tar` (`bsdtar`/libarchive) emit sorted, epoch-0
//!   (`1970-01-01T00:00:00Z`), `uid=0`/`gid=0`, metadata-stripped headers,
//!   piped through `gzip -n` when gzip compression is enabled.

use std::path::{Component, Path, PathBuf};

use anneal_action::{Action, ArtifactKind, CachePolicy};

use crate::context::RuleContext;
use crate::http::shell_single_quote;
use crate::providers::{
    resolve_routed_deps, route_data_inputs, Artifact, ArtifactSource, FileSet, ProviderSet,
};
use crate::rule::{Analysis, Rule, RuleError};
use crate::schema::{AttrSchema, AttrType};
use crate::toolchain::resolve_base_runtime;

const TAR_PKG_SCHEMA: &[AttrSchema] = &[
    AttrSchema::optional("srcs", AttrType::StringList),
    AttrSchema::optional("deps", AttrType::LabelOrMap),
    AttrSchema::optional("out", AttrType::String),
    AttrSchema::optional("compression", AttrType::String),
    AttrSchema::optional("prefix", AttrType::String),
];

fn validate_prefix(prefix: &str) -> Result<String, RuleError> {
    let trimmed = prefix.trim_matches('/');
    if trimmed.is_empty() {
        return Err(RuleError::Message(
            "tar_pkg: `prefix` must not be empty".to_owned(),
        ));
    }
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(RuleError::Message(format!(
                    "tar_pkg: `prefix` `{prefix}` must be a clean relative path"
                )));
            }
        }
    }
    Ok(trimmed.to_owned())
}

fn normalize_archive_rel_path(
    path: &Path,
    rule_name: &str,
) -> Result<(PathBuf, String), RuleError> {
    let mut clean = PathBuf::new();
    let mut segments: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                clean.push(seg);
                segments.push(seg.to_string_lossy().into_owned());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RuleError::Message(format!(
                    "{rule_name}: archive input path `{}` must be a clean relative path",
                    path.display()
                )));
            }
        }
    }
    if segments.is_empty() {
        return Err(RuleError::Message(format!(
            "{rule_name}: archive input path `{}` must not be empty",
            path.display()
        )));
    }
    Ok((clean, segments.join("/")))
}

fn artifact_kind_rank(kind: ArtifactKind) -> u8 {
    match kind {
        ArtifactKind::Tree => 0,
        ArtifactKind::File => 1,
        ArtifactKind::Executable => 2,
    }
}

fn artifact_source_sort_key(source: &ArtifactSource) -> (u8, String, String) {
    match source {
        ArtifactSource::Source(digest) => (0, digest.to_hex(), String::new()),
        ArtifactSource::Output { action, name } => (1, action.clone(), name.clone()),
    }
}

/// Canonicalize archive inputs (`srcs` + routed `deps`) for deterministic
/// packaging rules (`tar_pkg`, `oci_image`).
///
/// - Normalizes every path to clean relative components (dropping `.`).
/// - Sorts deterministically by forward-slash path, artifact kind, and source.
/// - Deduplicates exact duplicates (same path, kind, and source) so duplicate
///   or reordered declarations produce identical actions and digests.
/// - Rejects conflicting entries mapped to the same path with different source
///   or kind (preventing declaration-order-dependent overwrites).
/// - Rejects file-as-directory collisions where a non-`Tree` file occupies an
///   ancestor path of another input.
pub(crate) fn canonicalize_archive_inputs(
    rule_name: &str,
    inputs: Vec<Artifact>,
) -> Result<Vec<Artifact>, RuleError> {
    let mut normalized: Vec<(String, Artifact)> = Vec::with_capacity(inputs.len());
    for mut art in inputs {
        let (clean_path, slash_key) = normalize_archive_rel_path(&art.path, rule_name)?;
        art.path = clean_path;
        normalized.push((slash_key, art));
    }

    normalized.sort_by(|(ka, a), (kb, b)| {
        ka.cmp(kb)
            .then_with(|| artifact_kind_rank(a.kind).cmp(&artifact_kind_rank(b.kind)))
            .then_with(|| {
                artifact_source_sort_key(&a.source).cmp(&artifact_source_sort_key(&b.source))
            })
    });

    let mut deduped: Vec<(String, Artifact)> = Vec::with_capacity(normalized.len());
    for (key, art) in normalized {
        if let Some((prev_key, prev_art)) = deduped.last() {
            if *prev_key == key {
                if *prev_art == art {
                    continue;
                }
                return Err(RuleError::Message(format!(
                    "{rule_name}: conflicting inputs mapped to `{key}`"
                )));
            }
        }
        deduped.push((key, art));
    }

    // Check for file-as-directory collisions: a regular/executable file at `P`
    // cannot also serve as a parent directory for `P/...`. A `Tree` at `P` with
    // overlaid files at `P/...` is allowed and applied deterministically because
    // `P` sorts strictly before `P/...`.
    for (idx, (key, art)) in deduped.iter().enumerate() {
        if art.kind == ArtifactKind::Tree {
            continue;
        }
        let dir_prefix = format!("{key}/");
        for (other_key, _) in &deduped[idx + 1..] {
            if other_key.starts_with(&dir_prefix) {
                return Err(RuleError::Message(format!(
                    "{rule_name}: file input `{key}` conflicts with nested path `{other_key}`"
                )));
            }
            if !other_key.starts_with(key.as_str()) {
                break;
            }
        }
    }

    Ok(deduped.into_iter().map(|(_, art)| art).collect())
}

fn append_tar_emission(script: &mut String, entries_joined: &str, out_q: &str, gzip: bool) {
    let gnu_target = if gzip {
        format!("- -C .anneal-pkg {entries_joined} | gzip -n > {out_q}")
    } else {
        format!("{out_q} -C .anneal-pkg {entries_joined}")
    };
    let bsd_target = if gzip {
        format!("- -C .anneal-pkg --null -T \"$PWD/.anneal-pkg-list\" | gzip -n > {out_q}")
    } else {
        format!("{out_q} -C .anneal-pkg --null -T \"$PWD/.anneal-pkg-list\"")
    };
    let fallback_target = if gzip {
        format!("- -C .anneal-pkg {entries_joined} | gzip -n > {out_q}")
    } else {
        format!("{out_q} -C .anneal-pkg {entries_joined}")
    };

    script.push_str(&format!(
        "if tar --version 2>/dev/null | grep -q 'GNU tar'; then\n\
         \ttar --format=gnu --sort=name --mtime='UTC 1970-01-01' --owner=0 --group=0 --numeric-owner --no-acls --no-selinux --no-xattrs -cf {gnu_target}\n\
         elif tar --version 2>/dev/null | grep -qiE 'bsdtar|libarchive'; then\n\
         \tif touch -h -t 197001010000 .anneal-pkg 2>/dev/null; then\n\
         \t\tfind .anneal-pkg -exec touch -h -t 197001010000 {{}} +\n\
         \telse\n\
         \t\tfind .anneal-pkg ! -type l -exec touch -t 197001010000 {{}} +\n\
         \tfi\n\
         \t(cd .anneal-pkg && find {entries_joined} -print0 | sort -z) > .anneal-pkg-list\n\
         \ttar --no-xattrs --no-mac-metadata --no-fflags --uid=0 --gid=0 --uname= --gname= -n -cf {bsd_target}\n\
         else\n\
         \tif command -v find >/dev/null 2>&1; then\n\
         \t\tfind .anneal-pkg ! -type l -exec touch -t 197001010000 {{}} +\n\
         \tfi\n\
         \ttar -cf {fallback_target}\n\
         fi\n"
    ));
}

/// `tar_pkg(name, srcs?, deps?, out?, compression?, prefix?)` — package source
/// files and upstream `File`/`Tree` providers into a reproducible `.tar` or
/// `.tar.gz` archive.
pub struct TarPkg;

impl Rule for TarPkg {
    fn kind(&self) -> &'static str {
        "tar_pkg"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        TAR_PKG_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let direct_srcs = ctx.attrs().string_list_opt("srcs")?;
        let compression = ctx
            .attrs()
            .string_opt("compression")?
            .unwrap_or("gzip")
            .to_owned();
        if compression != "gzip" && compression != "none" {
            return Err(RuleError::Message(format!(
                "tar_pkg: unsupported compression {compression:?}; expected `gzip` or `none`"
            )));
        }
        let out = match ctx.attrs().string_opt("out")? {
            Some(o) => o.to_owned(),
            None => {
                let ext = if compression == "gzip" {
                    "tar.gz"
                } else {
                    "tar"
                };
                format!("{}.{ext}", ctx.label().target())
            }
        };
        let prefix = match ctx.attrs().string_opt("prefix")? {
            Some(p) => Some(validate_prefix(p)?),
            None => None,
        };

        let mut inputs: Vec<Artifact> = Vec::new();
        for src in direct_srcs {
            inputs.push(ctx.source_artifact(Path::new(src))?);
        }
        inputs.extend(resolve_routed_deps(ctx, "deps", "tar_pkg")?);
        if inputs.is_empty() {
            return Err(RuleError::Message(
                "tar_pkg: must declare at least one input via `srcs` or `deps`".to_owned(),
            ));
        }
        let inputs = canonicalize_archive_inputs("tar_pkg", inputs)?;

        let runtime = resolve_base_runtime(ctx)?;
        let action_id = format!("tar_pkg {}", ctx.label());

        let stage_base = match &prefix {
            Some(p) => format!(".anneal-pkg/{p}"),
            None => ".anneal-pkg".to_owned(),
        };
        let mut script = format!(
            "set -eu\n\
             umask 0022\n\
             export TZ=UTC LC_ALL=C COPYFILE_DISABLE=1\n\
             rm -rf .anneal-pkg .anneal-pkg-list\n\
             mkdir -p {}\n",
            shell_single_quote(&stage_base)
        );

        // Copy each input into the staging tree at its relative path (preserving dirs).
        let mut top_entries: Vec<String> = Vec::new();
        for art in &inputs {
            let rel = art.path.to_string_lossy().replace('\\', "/");
            let dest = format!("{stage_base}/{rel}");
            if let Some(parent) = Path::new(&dest).parent() {
                script.push_str(&format!(
                    "mkdir -p {}\n",
                    shell_single_quote(&parent.to_string_lossy())
                ));
            }
            match art.kind {
                ArtifactKind::File => {
                    script.push_str(&format!(
                        "rm -f {dest_q}\ncp {rel_q} {dest_q}\nchmod 0644 {dest_q}\n",
                        rel_q = shell_single_quote(&rel),
                        dest_q = shell_single_quote(&dest)
                    ));
                }
                ArtifactKind::Executable => {
                    script.push_str(&format!(
                        "rm -f {dest_q}\ncp {rel_q} {dest_q}\nchmod 0755 {dest_q}\n",
                        rel_q = shell_single_quote(&rel),
                        dest_q = shell_single_quote(&dest)
                    ));
                }
                ArtifactKind::Tree => {
                    script.push_str(&format!(
                        "mkdir -p {dest_q}\ncp -RP {rel_q}/. {dest_q}/\n",
                        rel_q = shell_single_quote(&rel),
                        dest_q = shell_single_quote(&dest)
                    ));
                }
            }
            if prefix.is_none() {
                let first_comp = art
                    .path
                    .components()
                    .next()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .unwrap_or_else(|| rel.clone());
                if !top_entries.contains(&first_comp) {
                    top_entries.push(first_comp);
                }
            }
        }

        // Normalize all staged directory and regular-file permissions using
        // coreutils `chmod -R` (available in `posix-runtime` without `find`) so
        // host umasks and tree source modes cannot leak into tar headers:
        // directories and user-executable files -> 0755, other regular files ->
        // 0644, special bits cleared, symlinks untouched.
        script.push_str("chmod -R go-rwx,u+rwX,go+rX,a-st .anneal-pkg\n");

        let archive_entries: Vec<String> = match &prefix {
            Some(p) => vec![shell_single_quote(p)],
            None => {
                top_entries.sort();
                top_entries.iter().map(|e| shell_single_quote(e)).collect()
            }
        };
        let entries_joined = archive_entries.join(" ");
        let out_q = shell_single_quote(&out);

        append_tar_emission(&mut script, &entries_joined, &out_q, compression == "gzip");

        let mut builder = Action::builder(
            action_id.clone(),
            vec!["sh".to_owned(), "-c".to_owned(), script],
        )
        .toolchain(runtime);
        builder = route_data_inputs(builder, &inputs)
            .output(out.clone(), PathBuf::from(&out))
            .platform_independent()
            .configured(ctx.config().clone(), Vec::new())
            .cache_policy(CachePolicy::Deterministic);

        Ok(Analysis {
            actions: vec![builder.try_build()?],
            providers: ProviderSet {
                files: Some(FileSet {
                    files: vec![Artifact {
                        path: PathBuf::from(&out),
                        source: ArtifactSource::Output {
                            action: action_id,
                            name: out,
                        },
                        kind: ArtifactKind::File,
                    }],
                }),
                ..Default::default()
            },
        })
    }
}
