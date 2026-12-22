//! Fixed-output HTTP fetch rules: `http_file` and `http_archive`.
//!
//! Safely exposes Anneal's native SHA-256 / SHA-512 fixed-output downloader
//! (`CachePolicy::FixedOutput`, pure-Rust `rustls`) to `BUILD` files and `.bzl`
//! macros without loosening network isolation on `genrule`.
//!
//! - `http_file(name, url, sha256 | sha512, out?, executable?)` downloads one
//!   hash-verified file and exports it as a `File` (or `Executable`) provider.
//! - `http_archive(name, url, sha256 | sha512, out_dir?, strip_prefix?, archive_type?)`
//!   downloads one hash-verified archive (`.tar`, `.tar.gz`, `.tgz`, `.tar.bz2`,
//!   `.tar.xz`, or `.zip`), extracts it deterministically (in-process pure-Rust
//!   for `.zip`, sealed `posix-runtime` `tar xf` for tarballs), and exports the
//!   extracted directory as a canonical `ArtifactKind::Tree` provider.

use std::path::{Component, Path, PathBuf};

use anneal_action::{Action, ArtifactKind, CachePolicy, ZipExtractSpec};
use anneal_core::{Digest, Sha512Digest};

use crate::context::RuleContext;
use crate::providers::{Artifact, ArtifactSource, FileSet, ProviderSet};
use crate::rule::{Analysis, Rule, RuleError};
use crate::schema::{AttrSchema, AttrType};
use crate::toolchain::resolve_base_runtime;

const HTTP_FILE_SCHEMA: &[AttrSchema] = &[
    AttrSchema::required("url", AttrType::String),
    AttrSchema::optional("sha256", AttrType::String),
    AttrSchema::optional("sha512", AttrType::String),
    AttrSchema::optional("out", AttrType::String),
    AttrSchema::optional("executable", AttrType::Bool),
];

const HTTP_ARCHIVE_SCHEMA: &[AttrSchema] = &[
    AttrSchema::required("url", AttrType::String),
    AttrSchema::optional("sha256", AttrType::String),
    AttrSchema::optional("sha512", AttrType::String),
    AttrSchema::optional("out_dir", AttrType::String),
    AttrSchema::optional("strip_prefix", AttrType::String),
    AttrSchema::optional("archive_type", AttrType::String),
];

pub(crate) enum PinnedHash {
    Sha256(Digest),
    Sha512(Sha512Digest),
}

/// Parse the mutually exclusive `sha256` / `sha512` pin attributes. `pinned`
/// names what is being pinned in the missing-hash diagnostic ("download",
/// "archive").
pub(crate) fn parse_pinned_hash(
    ctx: &RuleContext,
    rule_name: &str,
    pinned: &str,
) -> Result<PinnedHash, RuleError> {
    let sha256 = ctx.attrs().string_opt("sha256")?;
    let sha512 = ctx.attrs().string_opt("sha512")?;
    match (sha256, sha512) {
        (Some(hex), None) => {
            let d = Digest::from_hex(hex).map_err(|e| {
                RuleError::Message(format!("{rule_name}: invalid `sha256` hex {hex:?}: {e}"))
            })?;
            Ok(PinnedHash::Sha256(d))
        }
        (None, Some(sri)) => {
            let d = Sha512Digest::from_sri(sri).map_err(|e| {
                RuleError::Message(format!(
                    "{rule_name}: invalid `sha512` (expected `sha512-<base64>` SRI): {e}"
                ))
            })?;
            Ok(PinnedHash::Sha512(d))
        }
        (Some(_), Some(_)) => Err(RuleError::Message(format!(
            "{rule_name}: specify either `sha256` or `sha512`, not both"
        ))),
        (None, None) => Err(RuleError::Message(format!(
            "{rule_name}: must specify either `sha256` or `sha512` to pin the {pinned}"
        ))),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArchiveFormat {
    Tar,
    Zip,
}

pub(crate) fn parse_explicit_archive_type(
    rule_name: &str,
    archive_type: Option<&str>,
) -> Result<Option<ArchiveFormat>, RuleError> {
    match archive_type {
        Some("zip") => Ok(Some(ArchiveFormat::Zip)),
        Some("tar") => Ok(Some(ArchiveFormat::Tar)),
        Some(other) => Err(RuleError::Message(format!(
            "{rule_name}: unsupported `archive_type` {other:?} (expected \"tar\" or \"zip\")"
        ))),
        None => Ok(None),
    }
}

pub(crate) fn infer_archive_format(url: &str) -> ArchiveFormat {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    if without_query.to_ascii_lowercase().ends_with(".zip") {
        ArchiveFormat::Zip
    } else {
        ArchiveFormat::Tar
    }
}

fn default_filename_from_url(url: &str, fallback: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let candidate = without_query
        .rsplit('/')
        .next()
        .filter(|seg| !seg.is_empty() && *seg != "." && *seg != "..");
    candidate.unwrap_or(fallback).to_owned()
}

pub(crate) fn validate_strip_prefix(rule_name: &str, prefix: &str) -> Result<String, RuleError> {
    let trimmed = prefix.trim_matches('/');
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(RuleError::Message(format!(
            "{rule_name}: `strip_prefix` must not be empty"
        )));
    }
    let path = Path::new(trimmed);
    for comp in path.components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(RuleError::Message(format!(
                    "{rule_name}: `strip_prefix` `{prefix}` must be a clean relative path"
                )));
            }
        }
    }
    Ok(trimmed.to_owned())
}

/// Safely wrap a literal string in POSIX single quotes (`'` → `'\''`).
pub(crate) fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub(crate) enum ArchiveSource {
    Http,
    Repository(&'static str),
}

/// Fetch a pinned archive, then extract it offline into an immutable tree.
/// Repository rules require local extraction. This affects routing only.
pub(crate) fn lower_pinned_archive(
    ctx: &RuleContext,
    source: ArchiveSource,
    url: String,
    hash: PinnedHash,
    format: ArchiveFormat,
    out_dir: String,
    default_strip_prefix: Option<String>,
) -> Result<Analysis, RuleError> {
    let rule_name = match source {
        ArchiveSource::Http => "http_archive",
        ArchiveSource::Repository(name) => name,
    };
    let strip_prefix = match ctx.attrs().string_opt("strip_prefix")? {
        Some(p) => Some(validate_strip_prefix(rule_name, p)?),
        None => default_strip_prefix,
    };
    let fetch_id = format!("{rule_name} fetch {}", ctx.label());
    let fetch_output = PathBuf::from(format!(".anneal/fetch/{}.archive", ctx.label().target()));
    let fetch_builder = Action::builder(fetch_id.clone(), Vec::<String>::new())
        // All fetch outputs participate in package-level collision checks,
        // even though the extractor alone consumes this intermediate file.
        .output("archive", fetch_output)
        .platform_independent();
    let fetch_action = match hash {
        PinnedHash::Sha256(d) => fetch_builder.fetch(url, d),
        PinnedHash::Sha512(d) => fetch_builder.fetch_sha512(url, d),
    }
    .try_build()?;

    let extract_id = format!("{rule_name} extract {}", ctx.label());
    let extract_builder = match format {
        ArchiveFormat::Zip => Action::builder(extract_id.clone(), Vec::<String>::new())
            .dependency_input("archive", ".anneal-archive/archive", fetch_id, "archive")
            .output_tree(out_dir.clone(), PathBuf::from(&out_dir))
            .configured(ctx.config().clone(), Vec::new())
            .zip_extract(ZipExtractSpec {
                input_name: "archive".to_owned(),
                strip_prefix,
            }),
        ArchiveFormat::Tar => {
            let runtime = resolve_base_runtime(ctx)?;
            let out_q = shell_single_quote(&out_dir);
            let script = match strip_prefix {
                Some(prefix) => {
                    let prefix_q = shell_single_quote(&format!(".anneal-extract/{prefix}"));
                    format!(
                        "set -eu\n\
                         mkdir -p .anneal-extract {out_q}\n\
                         tar xf .anneal-archive/archive -C .anneal-extract\n\
                         test -d {prefix_q} && test ! -L {prefix_q}\n\
                         cp -R -P {prefix_q}/. {out_q}/\n"
                    )
                }
                None => format!(
                    "set -eu\n\
                     mkdir -p {out_q}\n\
                     tar xf .anneal-archive/archive -C {out_q}\n"
                ),
            };
            Action::builder(
                extract_id.clone(),
                vec!["sh".to_owned(), "-c".to_owned(), script],
            )
            .toolchain(runtime)
            .dependency_input("archive", ".anneal-archive/archive", fetch_id, "archive")
            .output_tree(out_dir.clone(), PathBuf::from(&out_dir))
            .platform_independent()
            .configured(ctx.config().clone(), Vec::new())
            .cache_policy(CachePolicy::Deterministic)
        }
    };
    let extract_action = match source {
        ArchiveSource::Repository(_) => extract_builder.local_extraction(),
        ArchiveSource::Http => extract_builder,
    }
    .try_build()?;

    Ok(Analysis {
        actions: vec![fetch_action, extract_action],
        providers: ProviderSet {
            files: Some(FileSet {
                files: vec![Artifact {
                    path: PathBuf::from(&out_dir),
                    source: ArtifactSource::Output {
                        action: extract_id,
                        name: out_dir,
                    },
                    kind: ArtifactKind::Tree,
                }],
            }),
            ..Default::default()
        },
    })
}

/// `http_file(name, url, sha256 | sha512, out?)` — download a single hash-pinned
/// file via Anneal's native fixed-output fetcher and expose it as a `File` provider.
pub struct HttpFile;

impl Rule for HttpFile {
    fn kind(&self) -> &'static str {
        "http_file"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        HTTP_FILE_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let url = ctx.attrs().string("url")?.to_owned();
        let hash = parse_pinned_hash(ctx, "http_file", "download")?;
        let out = match ctx.attrs().string_opt("out")? {
            Some(o) => o.to_owned(),
            None => default_filename_from_url(&url, ctx.label().target()),
        };
        let executable = ctx.attrs().bool_opt("executable")?.unwrap_or(false);

        let action_id = format!("http_file {}", ctx.label());
        let builder = Action::builder(action_id.clone(), Vec::<String>::new());
        let builder = if executable {
            builder.output_executable(out.clone(), PathBuf::from(&out))
        } else {
            builder.output(out.clone(), PathBuf::from(&out))
        }
        .platform_independent();
        let builder = match hash {
            PinnedHash::Sha256(d) => builder.fetch(url, d),
            PinnedHash::Sha512(d) => builder.fetch_sha512(url, d),
        };
        let action = builder.try_build()?;

        let kind = if executable {
            ArtifactKind::Executable
        } else {
            ArtifactKind::File
        };

        Ok(Analysis {
            actions: vec![action],
            providers: ProviderSet {
                files: Some(FileSet {
                    files: vec![Artifact {
                        path: PathBuf::from(&out),
                        source: ArtifactSource::Output {
                            action: action_id,
                            name: out,
                        },
                        kind,
                    }],
                }),
                ..Default::default()
            },
        })
    }
}

/// `http_archive(name, url, sha256 | sha512, out_dir?, strip_prefix?)` — download
/// a hash-pinned tar archive via native FOD, extract it deterministically inside a
/// sealed sandbox, and expose the directory as a canonical `Tree` provider.
pub struct HttpArchive;

impl Rule for HttpArchive {
    fn kind(&self) -> &'static str {
        "http_archive"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        HTTP_ARCHIVE_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let url = ctx.attrs().string("url")?.to_owned();
        let format =
            parse_explicit_archive_type("http_archive", ctx.attrs().string_opt("archive_type")?)?
                .unwrap_or_else(|| infer_archive_format(&url));
        let hash = parse_pinned_hash(ctx, "http_archive", "download")?;
        let out_dir = match ctx.attrs().string_opt("out_dir")? {
            Some(d) => d.to_owned(),
            None => ctx.label().target().to_owned(),
        };
        lower_pinned_archive(ctx, ArchiveSource::Http, url, hash, format, out_dir, None)
    }
}

#[cfg(test)]
mod tests {
    use super::{default_filename_from_url, validate_strip_prefix};

    #[test]
    fn default_filename_extracts_basename_and_strips_query() {
        assert_eq!(
            default_filename_from_url("https://example.com/a/b/spec.json?v=1#top", "fallback"),
            "spec.json"
        );
        assert_eq!(
            default_filename_from_url("https://example.com/", "fallback"),
            "fallback"
        );
    }

    #[test]
    fn validate_strip_prefix_rejects_traversal() {
        let validate = |p| validate_strip_prefix("http_archive", p);
        assert_eq!(validate("pkg-1.0/").unwrap(), "pkg-1.0");
        assert_eq!(validate("a/b").unwrap(), "a/b");
        assert!(validate("../escape").is_err());
        assert!(validate("/").is_err());
        assert!(validate("pkg\0suffix").is_err());
    }
}
