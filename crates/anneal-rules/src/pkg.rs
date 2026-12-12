//! `tar_pkg`: reproducible release archive packaging rule.
//!
//! Collects `srcs` and upstream `deps` (`File` and `Tree` providers — e.g.
//! compiled binaries from `cargo_workspace`, built assets from `pnpm_workspace`,
//! generated configs from `nickel_eval`, or extracted `http_archive` trees) into
//! a deterministic `.tar` or `.tar.gz` archive (`gzip -n` omits timestamps; GNU
//! `tar` normalizes sort order, mtime, and uid/gid).

use std::path::{Component, Path, PathBuf};

use anneal_action::{Action, ArtifactKind, CachePolicy};

use crate::context::RuleContext;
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

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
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
        // Deterministic input ordering.
        inputs.sort_by(|a, b| a.path.cmp(&b.path));

        let runtime = resolve_base_runtime(ctx)?;
        let action_id = format!("tar_pkg {}", ctx.label());

        let stage_base = match &prefix {
            Some(p) => format!(".anneal-pkg/{p}"),
            None => ".anneal-pkg".to_owned(),
        };
        let mut script = format!("set -eu\nmkdir -p {}\n", shell_single_quote(&stage_base));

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
                        "cp {} {}\n",
                        shell_single_quote(&rel),
                        shell_single_quote(&dest)
                    ));
                }
                ArtifactKind::Executable => {
                    script.push_str(&format!(
                        "cp {} {}\nchmod 0755 {}\n",
                        shell_single_quote(&rel),
                        shell_single_quote(&dest),
                        shell_single_quote(&dest)
                    ));
                }
                ArtifactKind::Tree => {
                    script.push_str(&format!(
                        "mkdir -p {}\ncp -R {}/. {}/\n",
                        shell_single_quote(&dest),
                        shell_single_quote(&rel),
                        shell_single_quote(&dest)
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

        let archive_entries: Vec<String> = match &prefix {
            Some(p) => vec![shell_single_quote(p)],
            None => {
                top_entries.sort();
                top_entries.iter().map(|e| shell_single_quote(e)).collect()
            }
        };
        let entries_joined = archive_entries.join(" ");
        let out_q = shell_single_quote(&out);

        // Emit deterministic tar (GNU tar normalizes sort/mtime/owner; BSD tar fallback
        // uses sorted entries), piped through `gzip -n` (no mtime/filename header) when
        // gzip compression is selected.
        if compression == "gzip" {
            script.push_str(&format!(
                "if tar --version 2>/dev/null | grep -q 'GNU tar'; then\n\
                 \ttar --sort=name --mtime='UTC 1970-01-01' --owner=0 --group=0 --numeric-owner -cf - -C .anneal-pkg {entries_joined} | gzip -n > {out_q}\n\
                 else\n\
                 \ttar -cf - -C .anneal-pkg {entries_joined} | gzip -n > {out_q}\n\
                 fi\n"
            ));
        } else {
            script.push_str(&format!(
                "if tar --version 2>/dev/null | grep -q 'GNU tar'; then\n\
                 \ttar --sort=name --mtime='UTC 1970-01-01' --owner=0 --group=0 --numeric-owner -cf {out_q} -C .anneal-pkg {entries_joined}\n\
                 else\n\
                 \ttar -cf {out_q} -C .anneal-pkg {entries_joined}\n\
                 fi\n"
            ));
        }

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
