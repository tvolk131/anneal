//! Semantic versions and Cargo-style version requirements for rule libraries.
//!
//! Deliberately small: `MAJOR.MINOR.PATCH[-PRE]` versions (no build metadata)
//! and requirements made of comma-separated comparators (`^`, `~`, `=`, `>`,
//! `>=`, `<`, `<=`, bare = caret, `*` and `1.*` / `1.2.*` wildcards). Pre-release
//! versions only satisfy a requirement that names a pre-release of the same
//! `MAJOR.MINOR.PATCH`, as in Cargo.

use std::cmp::Ordering;
use std::fmt;

/// A library version.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pre: Vec<Ident>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Ident {
    Num(u64),
    Alpha(String),
}

impl Version {
    /// A release version without pre-release identifiers.
    pub fn new(major: u64, minor: u64, patch: u64) -> Self {
        Version {
            major,
            minor,
            patch,
            pre: Vec::new(),
        }
    }

    /// Parse `MAJOR.MINOR.PATCH[-PRE]`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let bad = || format!("invalid version {text:?}: expected MAJOR.MINOR.PATCH");
        if text.len() > 64 {
            return Err(bad());
        }
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut parts = core.split('.');
        let major = number(parts.next()).ok_or_else(bad)?;
        let minor = number(parts.next()).ok_or_else(bad)?;
        let patch = number(parts.next()).ok_or_else(bad)?;
        if parts.next().is_some() {
            return Err(bad());
        }
        let pre = match pre {
            None => Vec::new(),
            Some(pre) => pre
                .split('.')
                .map(|id| {
                    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    {
                        Err(format!("invalid pre-release in version {text:?}"))
                    } else if id.bytes().all(|b| b.is_ascii_digit()) {
                        number(Some(id))
                            .map(Ident::Num)
                            .ok_or_else(|| format!("invalid pre-release in version {text:?}"))
                    } else {
                        Ok(Ident::Alpha(id.to_owned()))
                    }
                })
                .collect::<Result<_, _>>()?,
        };
        Ok(Version {
            major,
            minor,
            patch,
            pre,
        })
    }

    /// Whether this is a pre-release (`1.0.0-beta.1`).
    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }

    fn triple(&self) -> (u64, u64, u64) {
        (self.major, self.minor, self.patch)
    }
}

/// A decimal component without leading zeros.
fn number(part: Option<&str>) -> Option<u64> {
    let part = part?;
    if part.is_empty()
        || !part.bytes().all(|b| b.is_ascii_digit())
        || (part.len() > 1 && part.starts_with('0'))
    {
        return None;
    }
    part.parse().ok()
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.triple().cmp(&other.triple()).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(&other.pre) {
                        let ord = match (a, b) {
                            (Ident::Num(a), Ident::Num(b)) => a.cmp(b),
                            (Ident::Num(_), Ident::Alpha(_)) => Ordering::Less,
                            (Ident::Alpha(_), Ident::Num(_)) => Ordering::Greater,
                            (Ident::Alpha(a), Ident::Alpha(b)) => a.cmp(b),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        for (i, id) in self.pre.iter().enumerate() {
            f.write_str(if i == 0 { "-" } else { "." })?;
            match id {
                Ident::Num(n) => write!(f, "{n}")?,
                Ident::Alpha(s) => f.write_str(s)?,
            }
        }
        Ok(())
    }
}

/// A version requirement such as `^1.2`, `~0.3.1`, `>=1, <3` or `=2.0.0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionReq {
    text: String,
    comparators: Vec<Comparator>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Comparator {
    lower: Option<(Version, bool)>,
    upper: Option<(Version, bool)>,
    /// The explicit version written (for the pre-release rule).
    written: Option<Version>,
}

impl VersionReq {
    /// Parse a requirement. A bare version means caret (`1.2` == `^1.2`).
    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.len() > 128 {
            return Err(format!("invalid version requirement {text:?}"));
        }
        let comparators = trimmed
            .split(',')
            .map(|part| Comparator::parse(part.trim(), text))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(VersionReq {
            text: trimmed.to_owned(),
            comparators,
        })
    }

    /// Whether `version` satisfies every comparator.
    pub fn matches(&self, version: &Version) -> bool {
        if version.is_prerelease()
            && !self.comparators.iter().any(|c| {
                c.written
                    .as_ref()
                    .is_some_and(|w| w.is_prerelease() && w.triple() == version.triple())
            })
        {
            return false;
        }
        self.comparators.iter().all(|c| c.matches(version))
    }
}

impl fmt::Display for VersionReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Comparator {
    fn parse(part: &str, whole: &str) -> Result<Self, String> {
        let bad = || format!("invalid version requirement {whole:?}");
        let (op, rest) = ["<=", ">=", "=", "<", ">", "^", "~"]
            .iter()
            .find_map(|op| part.strip_prefix(op).map(|rest| (*op, rest.trim())))
            .unwrap_or(("^", part));
        if rest == "*" {
            return if op == "^" {
                Ok(Comparator {
                    lower: None,
                    upper: None,
                    written: None,
                })
            } else {
                Err(bad())
            };
        }
        // Partial version: MAJOR[.MINOR[.PATCH[-PRE]]], wildcards allowed at the end.
        let (core, pre) = match rest.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (rest, None),
        };
        let mut nums = Vec::new();
        let mut wildcard = false;
        for piece in core.split('.') {
            if wildcard {
                return Err(bad());
            }
            if piece == "*" || piece == "x" || piece == "X" {
                wildcard = true;
                continue;
            }
            nums.push(number(Some(piece)).ok_or_else(bad)?);
        }
        if nums.is_empty() || nums.len() > 3 || (pre.is_some() && nums.len() != 3) {
            return Err(bad());
        }
        let op = if wildcard {
            if op != "^" && op != "=" {
                return Err(bad());
            }
            "="
        } else {
            op
        };
        let full = if nums.len() == 3 {
            let text = match pre {
                Some(pre) => format!("{}.{}.{}-{pre}", nums[0], nums[1], nums[2]),
                None => format!("{}.{}.{}", nums[0], nums[1], nums[2]),
            };
            Some(Version::parse(&text).map_err(|_| bad())?)
        } else {
            None
        };
        let (major, minor, patch) = (nums[0], nums.get(1).copied(), nums.get(2).copied());
        let floor = full
            .clone()
            .unwrap_or_else(|| Version::new(major, minor.unwrap_or(0), patch.unwrap_or(0)));
        // The first version past the written precision (`1.2` -> `1.3.0`).
        let next_at_precision = || match (minor, patch) {
            (None, _) => Version::new(major + 1, 0, 0),
            (Some(minor), _) => Version::new(major, minor + 1, 0),
        };
        let caret_ceiling = || match (major, minor, patch) {
            (0, None, _) => Version::new(1, 0, 0),
            (0, Some(0), None) => Version::new(0, 1, 0),
            (0, Some(0), Some(p)) => Version::new(0, 0, p + 1),
            (0, Some(m), _) => Version::new(0, m + 1, 0),
            (maj, _, _) => Version::new(maj + 1, 0, 0),
        };
        let (lower, upper) = match op {
            "^" => (Some((floor, true)), Some((caret_ceiling(), false))),
            "~" => {
                let ceiling = match minor {
                    None => Version::new(major + 1, 0, 0),
                    Some(minor) => Version::new(major, minor + 1, 0),
                };
                (Some((floor, true)), Some((ceiling, false)))
            }
            "=" => match &full {
                Some(v) => (Some((v.clone(), true)), Some((v.clone(), true))),
                None => (Some((floor, true)), Some((next_at_precision(), false))),
            },
            ">" => match &full {
                Some(v) => (Some((v.clone(), false)), None),
                None => (Some((next_at_precision(), true)), None),
            },
            ">=" => (Some((floor, true)), None),
            "<" => (None, Some((floor, false))),
            "<=" => match &full {
                Some(v) => (None, Some((v.clone(), true))),
                None => (None, Some((next_at_precision(), false))),
            },
            _ => return Err(bad()),
        };
        Ok(Comparator {
            lower,
            upper,
            written: full,
        })
    }

    fn matches(&self, v: &Version) -> bool {
        let lower_ok = match &self.lower {
            None => true,
            Some((bound, true)) => v >= bound,
            Some((bound, false)) => v > bound,
        };
        let upper_ok = match &self.upper {
            None => true,
            Some((bound, true)) => v <= bound,
            // `<2.0.0` must not admit `2.0.0-beta`.
            Some((bound, false)) => {
                v < bound
                    && !(v.is_prerelease()
                        && !bound.is_prerelease()
                        && v.triple() == bound.triple())
            }
        };
        lower_ok && upper_ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(req: &str, v: &str) -> bool {
        VersionReq::parse(req)
            .unwrap()
            .matches(&Version::parse(v).unwrap())
    }

    #[test]
    fn caret_tilde_exact_and_ranges() {
        assert!(m("1.2", "1.9.0") && !m("1.2", "2.0.0") && !m("1.2", "1.1.9"));
        assert!(m("^0.2.3", "0.2.9") && !m("^0.2.3", "0.3.0"));
        assert!(m("^0.0.3", "0.0.3") && !m("^0.0.3", "0.0.4"));
        assert!(m("~1.2.3", "1.2.9") && !m("~1.2.3", "1.3.0"));
        assert!(m("=1.2.3", "1.2.3") && !m("=1.2.3", "1.2.4"));
        assert!(m(">=1, <3", "2.5.0") && !m(">=1, <3", "3.0.0"));
        assert!(m("1.*", "1.7.0") && !m("1.*", "2.0.0"));
        assert!(m("*", "9.9.9") && m("<=1.2", "1.2.7") && !m(">1.2", "1.2.9"));
    }

    #[test]
    fn prerelease_rules_and_ordering() {
        assert!(!m("^1", "2.0.0-beta.1"));
        assert!(!m("<2.0.0", "2.0.0-beta.1"));
        assert!(m("=2.0.0-beta.1", "2.0.0-beta.1"));
        assert!(m(">=2.0.0-beta.1", "2.0.0-beta.2"));
        let mut vs: Vec<Version> = [
            "1.0.0",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-beta",
            "0.9.0",
        ]
        .iter()
        .map(|v| Version::parse(v).unwrap())
        .collect();
        vs.sort();
        let printed: Vec<String> = vs.iter().map(ToString::to_string).collect();
        assert_eq!(
            printed,
            [
                "0.9.0",
                "1.0.0-alpha",
                "1.0.0-alpha.1",
                "1.0.0-beta",
                "1.0.0"
            ]
        );
    }

    #[test]
    fn rejects_malformed() {
        for bad in [
            "",
            "1",
            "1.2",
            "01.2.3",
            "1.2.3.4",
            "1.2.3-",
            "1.2.3-a..b",
            "v1.2.3",
        ] {
            assert!(Version::parse(bad).is_err(), "{bad}");
        }
        for bad in ["", ">*", "1.*.3", "^1.2.3.4", "=>1", "1.2-beta"] {
            assert!(VersionReq::parse(bad).is_err(), "{bad}");
        }
    }
}
