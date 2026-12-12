//! Target labels — the §19.4 grammar, restricted to what Milestone 1 uses.
//!
//! Supported here: absolute labels `//package/path` and `//package/path:target`.
//! Deferred to later layers: repo prefixes (`@repo//…`, reserved, v1 default
//! workspace only), package-relative `:target` (needs a base package for context),
//! and glob forms (`//crates/...`, `//pkg:*`) which are a *query* concept, not a
//! concrete target — they are rejected here so a `Label` always names exactly one
//! target.

use std::fmt;

/// A fully-qualified, canonical reference to exactly one target.
///
/// Fields are private and the only constructor validates against the grammar, so a
/// `Label` is always well-formed and always prints in canonical `//package:target`
/// form.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Label {
    /// Package path with no leading `//` and no trailing `:target` (may be empty
    /// for the root package).
    package: String,
    /// Target name within the package.
    target: String,
    /// Optional Buck2-style subtarget / output group selector (`//pkg:target[group]`).
    subtarget: Option<String>,
}

impl Label {
    /// Parse an absolute label. The target defaults to the last package segment
    /// when omitted (`//crates/my_lib` ⇒ `//crates/my_lib:my_lib`).
    ///
    /// Supports an optional Buck2-style output-group subtarget suffix:
    /// `//api:api[bin:ts-export]` or `//api[bin:ts-export]`.
    pub fn parse(s: &str) -> Result<Label, LabelParseError> {
        if s.starts_with('@') {
            return Err(LabelParseError::RepoUnsupported);
        }
        let rest = s.strip_prefix("//").ok_or(LabelParseError::NotAbsolute)?;
        if rest.contains('*') || rest.split('/').any(|seg| seg == "...") {
            return Err(LabelParseError::Glob);
        }

        // Peel off an optional trailing `[subtarget]` before splitting `package:target`
        // so colons inside subtarget names (e.g. `[bin:api-server]`) parse cleanly.
        let (head, subtarget) = if rest.contains('[') || rest.contains(']') {
            let Some((h, tail)) = rest.split_once('[') else {
                return Err(LabelParseError::BadSubtarget(rest.to_owned()));
            };
            let Some(sub) = tail.strip_suffix(']') else {
                return Err(LabelParseError::BadSubtarget(tail.to_owned()));
            };
            if !is_subtarget_name(sub) {
                return Err(LabelParseError::BadSubtarget(sub.to_owned()));
            }
            (h, Some(sub.to_owned()))
        } else {
            (rest, None)
        };

        let (package, explicit_target) = match head.split_once(':') {
            Some((p, t)) => (p, Some(t)),
            None => (head, None),
        };

        if !package.is_empty() {
            for seg in package.split('/') {
                if !is_identifier(seg) {
                    return Err(LabelParseError::BadPackage(package.to_owned()));
                }
            }
        }

        let target = match explicit_target {
            Some(t) => t.to_owned(),
            None => package
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .ok_or(LabelParseError::MissingTarget)?
                .to_owned(),
        };

        if !is_target_name(&target) {
            return Err(LabelParseError::BadTarget(target));
        }

        Ok(Label {
            package: package.to_owned(),
            target,
            subtarget,
        })
    }

    /// The package path (no leading `//`, no `:target`).
    pub fn package(&self) -> &str {
        &self.package
    }

    /// The target name within the package.
    pub fn target(&self) -> &str {
        &self.target
    }

    /// Optional output-group subtarget selector (`//api:api[bin:ts-export]` → `Some("bin:ts-export")`).
    pub fn subtarget(&self) -> Option<&str> {
        self.subtarget.as_deref()
    }

    /// Return the base target label with any `[subtarget]` selector stripped.
    pub fn base(&self) -> Label {
        Label {
            package: self.package.clone(),
            target: self.target.clone(),
            subtarget: None,
        }
    }
}

/// `identifier = [a-zA-Z0-9_][a-zA-Z0-9_\-]*`
fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// `target_name = [a-zA-Z0-9_][a-zA-Z0-9_\-.]*`
fn is_target_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// `subtarget = [a-zA-Z0-9_][a-zA-Z0-9_\-.:/]*` (no `..` or brackets)
fn is_subtarget_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() || c == '_' => {}
        _ => return false,
    }
    if s.contains("..") {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/'))
}

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.subtarget {
            Some(sub) => write!(f, "//{}:{}[{sub}]", self.package, self.target),
            None => write!(f, "//{}:{}", self.package, self.target),
        }
    }
}

impl fmt::Debug for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

/// Failure parsing a [`Label`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LabelParseError {
    /// `@repo//…` repo prefixes are reserved but unsupported in v1.
    RepoUnsupported,
    /// Label did not start with `//` (relative labels need a base package).
    NotAbsolute,
    /// Glob forms (`...`, `*`) are a query concept, not a concrete target.
    Glob,
    /// A package path segment violated the identifier grammar.
    BadPackage(String),
    /// The target name violated the grammar.
    BadTarget(String),
    /// The `[subtarget]` selector violated the grammar.
    BadSubtarget(String),
    /// `//` with an empty package and no explicit target.
    MissingTarget,
}

impl fmt::Display for LabelParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LabelParseError::RepoUnsupported => {
                f.write_str("repo prefixes (`@repo//…`) are reserved but unsupported in v1")
            }
            LabelParseError::NotAbsolute => f.write_str("label must be absolute (start with `//`)"),
            LabelParseError::Glob => {
                f.write_str("glob labels (`...`, `*`) are not a concrete target")
            }
            LabelParseError::BadPackage(p) => write!(f, "invalid package path {p:?}"),
            LabelParseError::BadTarget(t) => write!(f, "invalid target name {t:?}"),
            LabelParseError::BadSubtarget(s) => write!(f, "invalid subtarget selector {s:?}"),
            LabelParseError::MissingTarget => f.write_str("label `//` needs an explicit `:target`"),
        }
    }
}

impl std::error::Error for LabelParseError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Label {
        Label::parse(s).unwrap()
    }

    #[test]
    fn explicit_target() {
        let l = parse("//crates/anneal_core:anneal_core");
        assert_eq!(l.package(), "crates/anneal_core");
        assert_eq!(l.target(), "anneal_core");
        assert_eq!(l.to_string(), "//crates/anneal_core:anneal_core");
    }

    #[test]
    fn implied_target_is_last_segment() {
        let l = parse("//crates/my_lib");
        assert_eq!(l.target(), "my_lib");
        assert_eq!(l.to_string(), "//crates/my_lib:my_lib");
    }

    #[test]
    fn root_package_with_explicit_target() {
        let l = parse("//:tool");
        assert_eq!(l.package(), "");
        assert_eq!(l.target(), "tool");
        assert_eq!(l.to_string(), "//:tool");
    }

    #[test]
    fn dotted_target_name_allowed() {
        assert_eq!(parse("//pkg:a.b.c").target(), "a.b.c");
    }

    #[test]
    fn rejects_bad_forms() {
        assert_eq!(
            Label::parse("@repo//pkg"),
            Err(LabelParseError::RepoUnsupported)
        );
        assert_eq!(Label::parse("pkg:t"), Err(LabelParseError::NotAbsolute));
        assert_eq!(Label::parse("//crates/..."), Err(LabelParseError::Glob));
        assert_eq!(Label::parse("//pkg:*"), Err(LabelParseError::Glob));
        assert_eq!(Label::parse("//"), Err(LabelParseError::MissingTarget));
        assert!(matches!(
            Label::parse("//bad pkg:t"),
            Err(LabelParseError::BadPackage(_))
        ));
        assert!(matches!(
            Label::parse("//pkg:-bad"),
            Err(LabelParseError::BadTarget(_))
        ));
        assert!(matches!(
            Label::parse("//pkg:t[]"),
            Err(LabelParseError::BadSubtarget(_))
        ));
        assert!(matches!(
            Label::parse("//pkg:t[unclosed"),
            Err(LabelParseError::BadSubtarget(_))
        ));
        assert!(matches!(
            Label::parse("//pkg:t[bad..sub]"),
            Err(LabelParseError::BadSubtarget(_))
        ));
    }

    #[test]
    fn parses_subtarget_selectors() {
        let l = parse("//api:api[bin:ts-export]");
        assert_eq!(l.package(), "api");
        assert_eq!(l.target(), "api");
        assert_eq!(l.subtarget(), Some("bin:ts-export"));
        assert_eq!(l.to_string(), "//api:api[bin:ts-export]");
        assert_eq!(l.base().to_string(), "//api:api");
        assert_eq!(l.base().subtarget(), None);

        let implied = parse("//api[bins]");
        assert_eq!(implied.to_string(), "//api:api[bins]");
        assert_eq!(implied.subtarget(), Some("bins"));
    }
}
