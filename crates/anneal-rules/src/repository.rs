//! Pinned repository source rules: `github_repository` and `git_repository`.
//!
//! Safely fetches immutable, commit- and checksum-pinned repository source
//! trees using Anneal's native fixed-output HTTP(S) downloader
//! (`CachePolicy::FixedOutput`, pure-Rust `rustls`) and deterministic offline
//! extraction — reusing the same two-action lowering as [`crate::HttpArchive`].
//!
//! Neither rule invokes `git`, reads host Git configuration or credentials,
//! checks out working trees, runs hooks/filters/submodules, or executes any
//! script from the fetched repository.
//!
//! - `github_repository(name, repo, rev, sha256 | sha512, archive_url?, out_dir?, strip_prefix?, archive_type?)`
//!   fetches a commit archive for `owner/repo` at full 40-hex SHA `rev`
//!   (defaulting to `https://github.com/<owner>/<repo>/archive/<rev>.tar.gz`,
//!   or `.zip` when `archive_type = "zip"`, and stripping `<repo>-<rev>` unless
//!   `strip_prefix` overrides it) and exports the extracted directory as a
//!   canonical immutable `ArtifactKind::Tree` provider.
//! - `git_repository(name, remote, rev, sha256 | sha512, archive_url?, out_dir?, strip_prefix?, archive_type?)`
//!   fetches a commit archive for an HTTP(S) Git remote at full 40-hex SHA
//!   `rev`. Canonical `https://github.com/<owner>/<repo>[.git]` remotes derive
//!   their commit archive URL and `<repo>-<rev>` `strip_prefix` automatically
//!   when `archive_url` is omitted; non-GitHub remotes require an explicit
//!   `archive_url` whose path contains the full pinned commit `rev`.

use std::path::{Component, Path, PathBuf};

use crate::context::RuleContext;
use crate::http::{
    infer_archive_format, lower_pinned_archive, parse_explicit_archive_type, parse_pinned_hash,
    ArchiveFormat, ArchiveSource,
};
use crate::rule::{Analysis, Rule, RuleError};
use crate::schema::{AttrSchema, AttrType};

const GITHUB_REPOSITORY_SCHEMA: &[AttrSchema] = &[
    AttrSchema::required("repo", AttrType::String),
    AttrSchema::required("rev", AttrType::String),
    AttrSchema::optional("sha256", AttrType::String),
    AttrSchema::optional("sha512", AttrType::String),
    AttrSchema::optional("archive_url", AttrType::String),
    AttrSchema::optional("out_dir", AttrType::String),
    AttrSchema::optional("strip_prefix", AttrType::String),
    AttrSchema::optional("archive_type", AttrType::String),
];

const GIT_REPOSITORY_SCHEMA: &[AttrSchema] = &[
    AttrSchema::required("remote", AttrType::String),
    AttrSchema::required("rev", AttrType::String),
    AttrSchema::optional("sha256", AttrType::String),
    AttrSchema::optional("sha512", AttrType::String),
    AttrSchema::optional("archive_url", AttrType::String),
    AttrSchema::optional("out_dir", AttrType::String),
    AttrSchema::optional("strip_prefix", AttrType::String),
    AttrSchema::optional("archive_type", AttrType::String),
];

#[derive(Debug, PartialEq, Eq)]
enum ParsedRemote {
    Github { owner: String, repo: String },
    GithubMalformedPath,
    Other,
}

fn validate_commit_rev(rule_name: &str, rev: &str) -> Result<String, RuleError> {
    if rev.len() != 40 || !rev.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(RuleError::Message(format!(
            "{rule_name}: `rev` {rev:?} must be a full 40-character hexadecimal Git commit SHA \
             (branches, tags, and abbreviated SHAs are not allowed)"
        )));
    }
    Ok(rev.to_ascii_lowercase())
}

fn is_valid_github_owner(owner: &str) -> bool {
    !owner.is_empty()
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn is_valid_github_repo_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.to_ascii_lowercase().ends_with(".git")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn parse_github_repo<'a>(rule_name: &str, repo: &'a str) -> Result<(&'a str, &'a str), RuleError> {
    if repo.contains("://") {
        return Err(RuleError::Message(format!(
            "{rule_name}: `repo` {repo:?} must be `owner/repo`, not a URL \
             (use `git_repository` for full remote URLs)"
        )));
    }
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(RuleError::Message(format!(
            "{rule_name}: `repo` {repo:?} must have the form `owner/repo`"
        )));
    };
    if !is_valid_github_owner(owner) {
        return Err(RuleError::Message(format!(
            "{rule_name}: invalid GitHub owner {owner:?} in `repo` {repo:?}"
        )));
    }
    if name.to_ascii_lowercase().ends_with(".git") {
        return Err(RuleError::Message(format!(
            "{rule_name}: `repo` {repo:?} must omit the `.git` suffix"
        )));
    }
    if !is_valid_github_repo_name(name) {
        return Err(RuleError::Message(format!(
            "{rule_name}: invalid GitHub repository name {name:?} in `repo` {repo:?}"
        )));
    }
    Ok((owner, name))
}

fn parse_git_remote(rule_name: &str, remote: &str) -> Result<ParsedRemote, RuleError> {
    if remote.is_empty() || remote.contains('\0') || remote.chars().any(char::is_whitespace) {
        return Err(RuleError::Message(format!(
            "{rule_name}: `remote` {remote:?} must be a non-empty HTTP(S) URL"
        )));
    }
    if remote.contains('#') {
        return Err(RuleError::Message(format!(
            "{rule_name}: `remote` {remote:?} must not contain a `#` fragment (pin commits via `rev`)"
        )));
    }
    let uri = remote.parse::<ureq::http::Uri>().map_err(|_| {
        RuleError::Message(format!(
            "{rule_name}: `remote` {remote:?} must be a valid HTTP(S) URL \
             (SSH, `git://`, `file://`, and local paths are not supported)"
        ))
    })?;
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
        return Err(RuleError::Message(format!(
            "{rule_name}: `remote` {remote:?} must use `https://` or `http://` \
             (SSH, `git://`, and `file://` remotes are not supported)"
        )));
    }
    let Some(authority) = uri.authority() else {
        return Err(RuleError::Message(format!(
            "{rule_name}: `remote` {remote:?} must include a host"
        )));
    };
    if authority.as_str().contains('@') {
        return Err(RuleError::Message(format!(
            "{rule_name}: `remote` {remote:?} must not embed credentials or userinfo"
        )));
    }
    if uri.query().is_some() {
        return Err(RuleError::Message(format!(
            "{rule_name}: `remote` {remote:?} must not include a query string (pin commits via `rev`)"
        )));
    }
    let trimmed_path = uri.path().trim_matches('/');
    if trimmed_path.is_empty() {
        return Err(RuleError::Message(format!(
            "{rule_name}: `remote` {remote:?} must include a repository path"
        )));
    }

    let is_github_host =
        authority.host().eq_ignore_ascii_case("github.com") && authority.port_u16().is_none();
    if is_github_host {
        if uri.scheme_str() != Some("https") {
            return Err(RuleError::Message(format!(
                "{rule_name}: GitHub `remote` {remote:?} must use `https://`"
            )));
        }
        let mut segments = trimmed_path.split('/');
        if let (Some(owner), Some(raw_repo), None) =
            (segments.next(), segments.next(), segments.next())
        {
            let repo = raw_repo.strip_suffix(".git").unwrap_or(raw_repo);
            if is_valid_github_owner(owner) && is_valid_github_repo_name(repo) {
                return Ok(ParsedRemote::Github {
                    owner: owner.to_owned(),
                    repo: repo.to_owned(),
                });
            }
        }
        return Ok(ParsedRemote::GithubMalformedPath);
    }

    Ok(ParsedRemote::Other)
}

fn path_contains_commit(path: &str, rev_lower: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut start = 0;
    while let Some(pos) = lower[start..].find(rev_lower) {
        let abs = start + pos;
        let before_is_hex = abs > 0 && bytes[abs - 1].is_ascii_hexdigit();
        let after = abs + rev_lower.len();
        let after_is_hex = after < bytes.len() && bytes[after].is_ascii_hexdigit();
        if !before_is_hex && !after_is_hex {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn validate_archive_url(rule_name: &str, url: &str, rev_lower: &str) -> Result<String, RuleError> {
    if url.is_empty() || url.contains('\0') || url.chars().any(char::is_whitespace) {
        return Err(RuleError::Message(format!(
            "{rule_name}: `archive_url` {url:?} must be a non-empty HTTP(S) URL"
        )));
    }
    if url.contains('#') {
        return Err(RuleError::Message(format!(
            "{rule_name}: `archive_url` {url:?} must not contain a `#` fragment"
        )));
    }
    let uri = url
        .parse::<ureq::http::Uri>()
        .map_err(|_| RuleError::Message(format!("{rule_name}: invalid `archive_url` {url:?}")))?;
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
        return Err(RuleError::Message(format!(
            "{rule_name}: `archive_url` {url:?} must use `https://` or `http://`"
        )));
    }
    let Some(authority) = uri.authority() else {
        return Err(RuleError::Message(format!(
            "{rule_name}: `archive_url` {url:?} must include a host"
        )));
    };
    if authority.as_str().contains('@') {
        return Err(RuleError::Message(format!(
            "{rule_name}: `archive_url` {url:?} must not embed credentials or userinfo"
        )));
    }
    if !path_contains_commit(uri.path(), rev_lower) {
        return Err(RuleError::Message(format!(
            "{rule_name}: `archive_url` path must contain the full pinned commit `{rev_lower}`"
        )));
    }
    Ok(url.to_owned())
}

fn validate_out_dir(rule_name: &str, out_dir: &str) -> Result<String, RuleError> {
    let trimmed = out_dir.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().any(char::is_whitespace) {
        return Err(RuleError::Message(format!(
            "{rule_name}: `out_dir` {out_dir:?} must be a non-empty relative path without whitespace"
        )));
    }
    let path = Path::new(trimmed);
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => normalized.push(seg),
            _ => {
                return Err(RuleError::Message(format!(
                    "{rule_name}: `out_dir` {out_dir:?} must be a clean relative path"
                )));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(RuleError::Message(format!(
            "{rule_name}: `out_dir` {out_dir:?} must not be empty"
        )));
    }
    Ok(normalized.to_string_lossy().into_owned())
}

fn github_archive_url(owner: &str, repo: &str, rev_lower: &str, format: ArchiveFormat) -> String {
    let ext = match format {
        ArchiveFormat::Tar => "tar.gz",
        ArchiveFormat::Zip => "zip",
    };
    format!("https://github.com/{owner}/{repo}/archive/{rev_lower}.{ext}")
}

/// `github_repository(name, repo, rev, sha256 | sha512, archive_url?, out_dir?, strip_prefix?, archive_type?)`
/// — download a commit- and checksum-pinned GitHub repository archive via
/// native fixed-output fetch, verify its digest before extraction, extract it
/// deterministically offline, and export an immutable `ArtifactKind::Tree`.
pub struct GithubRepository;

impl Rule for GithubRepository {
    fn kind(&self) -> &'static str {
        "github_repository"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        GITHUB_REPOSITORY_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let rule_name = self.kind();
        let (owner, repo_name) = parse_github_repo(rule_name, ctx.attrs().string("repo")?)?;
        let rev = validate_commit_rev(rule_name, ctx.attrs().string("rev")?)?;
        let hash = parse_pinned_hash(ctx, rule_name, "archive")?;
        let explicit_format =
            parse_explicit_archive_type(rule_name, ctx.attrs().string_opt("archive_type")?)?;

        let (url, format) = match ctx.attrs().string_opt("archive_url")? {
            Some(mirror) => {
                let url = validate_archive_url(rule_name, mirror, &rev)?;
                let format = explicit_format.unwrap_or_else(|| infer_archive_format(&url));
                (url, format)
            }
            None => {
                let format = explicit_format.unwrap_or(ArchiveFormat::Tar);
                let url = github_archive_url(owner, repo_name, &rev, format);
                (url, format)
            }
        };

        let out_dir = ctx
            .attrs()
            .string_opt("out_dir")?
            .unwrap_or(ctx.label().target());
        lower_pinned_archive(
            ctx,
            ArchiveSource::Repository(rule_name),
            url,
            hash,
            format,
            validate_out_dir(rule_name, out_dir)?,
            Some(format!("{repo_name}-{rev}")),
        )
    }
}

/// `git_repository(name, remote, rev, sha256 | sha512, archive_url?, out_dir?, strip_prefix?, archive_type?)`
/// — download a commit- and checksum-pinned Git source archive via native
/// fixed-output fetch, verify its digest before extraction, extract it
/// deterministically offline, and export an immutable `ArtifactKind::Tree`.
///
/// Canonical `https://github.com/<owner>/<repo>[.git]` remotes infer their
/// archive URL and `<repo>-<rev>` prefix when `archive_url` is omitted.
/// Non-GitHub remotes require an explicit `archive_url` whose path contains
/// the full pinned 40-hex commit `rev`.
pub struct GitRepository;

impl Rule for GitRepository {
    fn kind(&self) -> &'static str {
        "git_repository"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        GIT_REPOSITORY_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let rule_name = self.kind();
        let remote = parse_git_remote(rule_name, ctx.attrs().string("remote")?)?;
        let rev = validate_commit_rev(rule_name, ctx.attrs().string("rev")?)?;
        let hash = parse_pinned_hash(ctx, rule_name, "archive")?;
        let explicit_format =
            parse_explicit_archive_type(rule_name, ctx.attrs().string_opt("archive_type")?)?;

        let (url, format, default_strip_prefix) = match ctx.attrs().string_opt("archive_url")? {
            Some(mirror) => {
                let url = validate_archive_url(rule_name, mirror, &rev)?;
                let format = explicit_format.unwrap_or_else(|| infer_archive_format(&url));
                (url, format, None)
            }
            None => match remote {
                ParsedRemote::Github { owner, repo } => {
                    let format = explicit_format.unwrap_or(ArchiveFormat::Tar);
                    let url = github_archive_url(&owner, &repo, &rev, format);
                    let default_prefix = format!("{repo}-{rev}");
                    (url, format, Some(default_prefix))
                }
                ParsedRemote::GithubMalformedPath => {
                    return Err(RuleError::Message(format!(
                        "{rule_name}: GitHub `remote` must have the form \
                         `https://github.com/<owner>/<repo>[.git]` (or provide an explicit `archive_url`)"
                    )));
                }
                ParsedRemote::Other => {
                    return Err(RuleError::Message(format!(
                        "{rule_name}: non-GitHub remotes require an explicit `archive_url` \
                         whose path contains the full pinned commit `{rev}` \
                         (Anneal fetches hash-pinned commit archives without running host `git`)"
                    )));
                }
            },
        };

        let out_dir = ctx
            .attrs()
            .string_opt("out_dir")?
            .unwrap_or(ctx.label().target());
        lower_pinned_archive(
            ctx,
            ArchiveSource::Repository(rule_name),
            url,
            hash,
            format,
            validate_out_dir(rule_name, out_dir)?,
            default_strip_prefix,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::validate_strip_prefix;

    const REV: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn validates_full_commit_sha_only() {
        assert_eq!(validate_commit_rev("github_repository", REV).unwrap(), REV);
        assert_eq!(
            validate_commit_rev("github_repository", &REV.to_ascii_uppercase()).unwrap(),
            REV
        );
        for bad in [
            "",
            "main",
            "v1.0.0",
            "HEAD",
            "refs/heads/main",
            "01234567",
            "0123456789abcdef0123456789abcdef0123456",
            "0123456789abcdef0123456789abcdef012345678",
            "0123456789abcdef0123456789abcdef0123456g",
            "0123456789abcdef0123456789abcdef012345670123456789abcdef01234567",
        ] {
            assert!(
                validate_commit_rev("github_repository", bad).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn validates_github_repo_slugs() {
        assert_eq!(
            parse_github_repo("github_repository", "acme/widget").unwrap(),
            ("acme", "widget")
        );
        assert_eq!(
            parse_github_repo("github_repository", "my-org/tool_v2.rs").unwrap(),
            ("my-org", "tool_v2.rs")
        );
        for bad in [
            "",
            "acme",
            "acme/widget/extra",
            "/acme/widget",
            "acme/widget/",
            "acme/widget.git",
            "https://github.com/acme/widget",
            "-acme/widget",
            "acme-/widget",
            "acme/..",
            "acme/.",
            "acme/bad name",
        ] {
            assert!(
                parse_github_repo("github_repository", bad).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn parses_git_remotes_and_rejects_unsafe_forms() {
        assert_eq!(
            parse_git_remote("git_repository", "https://github.com/acme/widget").unwrap(),
            ParsedRemote::Github {
                owner: "acme".into(),
                repo: "widget".into(),
            }
        );
        assert_eq!(
            parse_git_remote("git_repository", "https://GITHUB.COM/acme/widget.git/").unwrap(),
            ParsedRemote::Github {
                owner: "acme".into(),
                repo: "widget".into(),
            }
        );
        assert_eq!(
            parse_git_remote("git_repository", "https://gitlab.com/group/sub/widget.git").unwrap(),
            ParsedRemote::Other
        );
        assert_eq!(
            parse_git_remote("git_repository", "http://127.0.0.1:8080/widget.git").unwrap(),
            ParsedRemote::Other
        );
        for bad in [
            "",
            "git@github.com:acme/widget.git",
            "ssh://git@github.com/acme/widget.git",
            "git://github.com/acme/widget.git",
            "file:///tmp/widget",
            "/tmp/widget",
            "http://github.com/acme/widget",
            "https://user:token@github.com/acme/widget.git",
            "https://gitlab.com/group/widget.git#main",
            "https://gitlab.com/group/widget.git?rev=123",
            "https://gitlab.com/",
        ] {
            assert!(parse_git_remote("git_repository", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn validates_archive_urls_contain_exact_pinned_commit_in_path() {
        assert!(validate_archive_url(
            "git_repository",
            &format!("https://mirror.example/repo/archive/{REV}.tar.gz"),
            REV
        )
        .is_ok());
        assert!(validate_archive_url(
            "git_repository",
            &format!("http://127.0.0.1:9999/widget-{REV}.zip"),
            REV
        )
        .is_ok());
        for bad in [
            "https://mirror.example/repo/archive/main.tar.gz".to_owned(),
            format!("https://mirror.example/repo/archive.tar.gz?rev={REV}"),
            format!("https://mirror.example/repo/archive/{REV}deadbeef.tar.gz"),
            format!("https://mirror.example/repo/archive/{REV}.tar.gz#frag"),
            format!("https://user:pass@mirror.example/repo/archive/{REV}.tar.gz"),
            format!("file:///tmp/{REV}.tar.gz"),
        ] {
            assert!(
                validate_archive_url("git_repository", &bad, REV).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn validates_out_dir_and_strip_prefix() {
        assert_eq!(
            validate_out_dir("git_repository", "vendor/dep/").unwrap(),
            "vendor/dep"
        );
        for bad in ["", ".", "..", "../escape", "/abs", "a/../b", "has space"] {
            assert!(validate_out_dir("git_repository", bad).is_err(), "{bad}");
        }
        assert_eq!(
            validate_strip_prefix("git_repository", "repo-1.0/").unwrap(),
            "repo-1.0"
        );
        assert_eq!(
            validate_strip_prefix("git_repository", "a/b").unwrap(),
            "a/b"
        );
        for bad in ["", "/", ".", "../escape", "a/../b"] {
            assert!(
                validate_strip_prefix("git_repository", bad).is_err(),
                "{bad}"
            );
        }
    }
}
