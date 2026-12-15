//! Match Git source identities from Cargo.lock to explicitly pinned source archives.

use std::collections::BTreeSet;

use anneal_core::Digest;
use toml::{Table, Value};

use super::LockDep;
use crate::{AttrValue, RuleError};

pub(super) struct GitSource {
    // Cargo matches the original repository and selector, without the precise commit.
    pub id: String,
    pub settings: Table,
}

pub(super) fn dependency<'a>(
    source: &'a str,
    pin: Option<&AttrValue>,
    encoded_selectors: bool,
    git_ids: &mut BTreeSet<&'a str>,
) -> Result<LockDep, RuleError> {
    let error =
        |msg: &str| RuleError::Message(format!("cargo_workspace: git_sources[{source:?}]: {msg}"));
    let (id, commit) = source.split_once('#').unwrap_or((source, ""));
    if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(error(
            "Cargo.lock must pin a full 40-hex Git commit after #",
        ));
    }
    if !git_ids.insert(id) {
        return Err(error(
            "multiple packages or commits for one Git source require a committed vendor/ directory",
        ));
    }
    let location = id.strip_prefix("git+").expect("Git lockfile source");
    let (repo, query) = location
        .split_once('?')
        .map_or((location, None), |(repo, q)| (repo, Some(q)));
    let mut settings = Table::new();
    settings.insert("git".into(), Value::String(repo.into()));
    if let Some(query) = query {
        let (key, value) = query
            .split_once('=')
            .filter(|(key, value)| {
                matches!(*key, "rev" | "tag" | "branch")
                    && !value.is_empty()
                    && !value.contains('&')
            })
            .ok_or_else(|| error("expected one rev, tag or branch selector in Cargo.lock"))?;
        let value = if encoded_selectors {
            decode_selector(value).ok_or_else(|| error("invalid Git selector encoding"))?
        } else {
            value.to_owned()
        };
        if key == "rev"
            && value.len() == 40
            && value.bytes().all(|b| b.is_ascii_hexdigit())
            && !value.eq_ignore_ascii_case(commit)
        {
            return Err(error("Git rev disagrees with the locked commit"));
        }
        settings.insert(key.into(), Value::String(value));
    }

    let pin = pin
        .ok_or_else(|| error("missing archive pin for this exact Cargo.lock source and commit"))?
        .as_dict()
        .ok_or_else(|| error("expected a dict with url and sha256"))?;
    if pin
        .keys()
        .any(|key| !matches!(key.as_str(), "url" | "sha256"))
    {
        return Err(error("only url and sha256 are supported"));
    }
    let url = pin
        .get("url")
        .and_then(AttrValue::as_str)
        .ok_or_else(|| error("missing archive url"))?;
    let uri = url
        .parse::<ureq::http::Uri>()
        .map_err(|_| error("invalid archive url"))?;
    if !matches!(uri.scheme_str(), Some("http" | "https"))
        || uri.host().is_none()
        || url.contains('#')
    {
        return Err(error("expected an HTTP(S) archive url without a fragment"));
    }
    if !uri.path().contains(commit) {
        return Err(error(
            "archive url path must contain the full locked commit",
        ));
    }
    let hash = pin
        .get("sha256")
        .and_then(AttrValue::as_str)
        .ok_or_else(|| error("missing archive sha256"))?;
    let checksum = Digest::from_hex(hash).map_err(|_| error("expected a 64-hex archive sha256"))?;
    // Include both pins in the directory name. Even when only the archive hash
    // changes, the merged config partitions Cargo's persistent target state.
    let identity = Digest::of(format!("{source}\n{checksum}").as_bytes());
    let base = format!("git.{identity}");
    settings.insert("replace-with".into(), Value::String(base.clone()));
    Ok(LockDep {
        base,
        url: url.into(),
        checksum,
        git: Some(GitSource {
            id: id.into(),
            settings,
        }),
    })
}

// Lockfile v4 uses form-encoded selectors (e.g. branch=release%2F1).
fn decode_selector(value: &str) -> Option<String> {
    let mut bytes = value.bytes();
    let mut decoded = Vec::with_capacity(value.len());
    while let Some(b) = bytes.next() {
        decoded.push(match b {
            b'%' => {
                let hi = char::from(bytes.next()?).to_digit(16)?;
                let lo = char::from(bytes.next()?).to_digit(16)?;
                (hi * 16 + lo) as u8
            }
            b'+' => b' ',
            _ => b,
        });
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn pin() -> AttrValue {
        AttrValue::Dict(
            [
                (
                    "url".into(),
                    AttrValue::String(format!("https://example.invalid/{COMMIT}.tar.gz")),
                ),
                (
                    "sha256".into(),
                    AttrValue::String(Digest::of(b"archive").to_hex()),
                ),
            ]
            .into(),
        )
    }

    #[test]
    fn matches_cargos_selector_without_the_commit_fragment() {
        let repo = "https://example.invalid/project";
        for (query, encoded, selector) in [
            ("", true, None),
            ("?rev=01234567", true, Some(("rev", "01234567"))),
            ("?tag=v1%2Bbuild", true, Some(("tag", "v1+build"))),
            ("?tag=v1+build", false, Some(("tag", "v1+build"))),
            ("?branch=release%2F1", true, Some(("branch", "release/1"))),
        ] {
            let id = format!("git+{repo}{query}");
            let source = format!("{id}#{COMMIT}");
            let dep = dependency(&source, Some(&pin()), encoded, &mut BTreeSet::new()).unwrap();
            let git = dep.git.unwrap();
            assert_eq!(git.id, id);
            assert_eq!(git.settings["git"].as_str(), Some(repo));
            assert_eq!(
                git.settings["replace-with"].as_str(),
                Some(dep.base.as_str())
            );
            if let Some((key, value)) = selector {
                assert_eq!(git.settings[key].as_str(), Some(value));
            } else {
                assert_eq!(git.settings.len(), 2);
            }
        }
    }

    #[test]
    fn rejects_ambiguous_or_inconsistent_git_sources() {
        for query in [
            "?tag=stable&branch=next",
            "?rev=1111111111111111111111111111111111111111",
            "?branch=%ZZ",
            "?branch=",
        ] {
            let source = format!("git+https://example.invalid/project{query}#{COMMIT}");
            assert!(
                dependency(&source, Some(&pin()), true, &mut BTreeSet::new()).is_err(),
                "{source}"
            );
        }
        let source = format!("git+https://example.invalid/project#{COMMIT}");
        let mut seen = BTreeSet::new();
        dependency(&source, Some(&pin()), true, &mut seen).unwrap();
        assert!(dependency(&source, Some(&pin()), true, &mut seen).is_err());
    }
}
