//! The rustc dep-info format shared by the compiler cache and Cargo checkpoints.
//! Policy (allowed roots, macro eligibility and freshness) belongs to each caller.

use std::collections::BTreeSet;

/// Appended by the wrapper only for units without procedural macro dependencies.
pub const NO_MACROS: &[u8] = b"\n# anneal:no-proc-macro-dependencies\n";

/// rustc repeats prerequisites for each output. Retain each path and variable once.
#[derive(Debug, Default)]
pub struct DepInfo<'a> {
    pub files: BTreeSet<String>,
    pub env: BTreeSet<&'a str>,
}

/// Accept rustc's single-line rules, empty targets, and observed environment.
/// An unfamiliar record invalidates the entire observation. In particular,
/// rustc escapes spaces but emits literal Unix backslashes, so other backslash
/// sequences are ambiguous and must never be interpreted as path separators.
pub fn parse_dep_info(text: &str) -> Option<DepInfo<'_>> {
    if text.contains('\0') {
        return None;
    }
    let mut info = DepInfo::default();
    for line in text.lines() {
        if line.is_empty() || line == "# anneal:no-proc-macro-dependencies" {
            continue;
        }
        if let Some(dep) = line.strip_prefix("# env-dep:") {
            let name = dep.split('=').next()?;
            if name.is_empty() || name.contains('\\') {
                return None;
            }
            info.env.insert(name);
            continue;
        }
        if line.starts_with('#') {
            return None;
        }
        let Some((target, rhs)) = line.split_once(": ") else {
            // rustc emits a phony target for each prerequisite.
            if line.len() > 1 && line.ends_with(':') {
                continue;
            }
            return None;
        };
        if target.is_empty() || rhs.is_empty() {
            return None;
        }
        let mut path = String::new();
        let mut chars = rhs.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' if chars.next()? == ' ' => path.push(' '),
                ' ' if !path.is_empty() => {
                    info.files.insert(std::mem::take(&mut path));
                }
                '\\' | ' ' | '\t' | '\r' => return None,
                _ => path.push(c),
            }
        }
        if path.is_empty() {
            return None;
        }
        info.files.insert(path);
    }
    (!info.files.is_empty()).then_some(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_repeated_rules_escaped_spaces_and_optional_env() {
        let text = "lib.d: src/a\\ b.rs other:rs\nlib.rlib: src/a\\ b.rs other:rs\n\n\
                    src/a\\ b.rs:\nother:rs:\n# env-dep:UNSET\n# env-dep:MSG=a: b=c\n\
                    # anneal:no-proc-macro-dependencies\n";
        let info = parse_dep_info(text).unwrap();
        assert_eq!(
            info.files.into_iter().collect::<Vec<_>>(),
            ["other:rs", "src/a b.rs"]
        );
        assert_eq!(info.env, BTreeSet::from(["MSG", "UNSET"]));
    }

    #[test]
    fn never_returns_a_partial_observation() {
        for bad in [
            "# future-dep:FOO",
            "# env-dep:",
            "# env-dep:=value",
            "malformed",
            "x: dir\\file",
            "x: path\\",
            "x: a\tb",
            "x: \0",
            ": path",
            "x: ",
        ] {
            assert!(
                parse_dep_info(&format!("lib.d: lib.rs\n{bad}\n")).is_none(),
                "{bad:?}"
            );
        }
        assert!(parse_dep_info("src/lib.rs:\n# env-dep:NAME\n").is_none());
    }
}
