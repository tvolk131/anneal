//! Authoritative interpretation of loaded target declarations.
//!
//! Every command that looks *through* an `alias`, asks which concrete target
//! produces a routed input, or derives the runnable operations of a target goes
//! through this module, so `discover`, `plan`, `audit`, `test` and scenario
//! sources cannot drift apart on what a label means.
//!
//! The functions here are pure graph reads. Callers keep their own policy on top:
//! whether a missing target is an error, how a cycle is reported, which rule
//! kinds are accepted. [`AliasError`] therefore carries the labels each caller
//! needs to keep its existing diagnostics.

use std::collections::BTreeSet;
use std::fmt;

use anneal_core::Label;
use anneal_loader::{TargetDecl, TargetGraph};
use anneal_rules::AttrValue;

/// The label an `alias` declaration points at: its `actual` attribute, or its
/// single resolved dependency when the attribute is not retained. `None` for any
/// other rule kind, or for a malformed alias with no target.
pub fn alias_actual(decl: &TargetDecl) -> Option<&Label> {
    if decl.kind != "alias" {
        return None;
    }
    decl.attrs
        .label("actual")
        .ok()
        .or_else(|| decl.deps.first())
}

/// Why an alias chain could not be followed to a concrete declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasError {
    /// The chain ends at a label with no declaration in the graph. `label` is the
    /// label reached so far, including any output group carried along the chain.
    Missing { label: Label },
    /// An alias declares no target. `alias` carries the requested output group.
    NoActual { alias: Label },
    /// The chain re-enters `alias` (a base label).
    Cycle { alias: Label },
    /// Both the selection so far (`label`) and the alias target (`actual`) pin an
    /// output group, so the selection is ambiguous.
    ConflictingSubtarget { label: Label, actual: Label },
}

impl fmt::Display for AliasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AliasError::Missing { label } => write!(f, "target {label} not found"),
            AliasError::NoActual { alias } => write!(f, "alias {alias} has no actual target"),
            AliasError::Cycle { alias } => write!(f, "alias cycle detected at {alias}"),
            AliasError::ConflictingSubtarget { label, actual } => {
                write!(
                    f,
                    "cannot select another group on {label} pointing to {actual}"
                )
            }
        }
    }
}

impl std::error::Error for AliasError {}

/// A label followed through every `alias` to the concrete declaration it names.
#[derive(Debug, Clone)]
pub struct Resolved<'g> {
    /// The concrete (non-alias) declaration.
    pub decl: &'g TargetDecl,
    /// The concrete label including the effective output group, whether it came
    /// from the request or was pinned by an alias on the way.
    pub label: Label,
    /// Base labels of the aliases traversed, in order. Empty for a direct label.
    pub via: Vec<Label>,
}

impl Resolved<'_> {
    /// The effective output group selected on the concrete target.
    pub fn subtarget(&self) -> Option<&str> {
        self.label.subtarget()
    }

    /// Whether at least one alias was traversed.
    pub fn through_alias(&self) -> bool {
        !self.via.is_empty()
    }
}

/// Follow `requested` through any chain of aliases.
///
/// An output group on the request is carried to the alias target; an alias may
/// pin a group itself, but only when no group is selected yet. A direct
/// (non-alias) label resolves to itself.
pub fn resolve<'g>(graph: &'g TargetGraph, requested: &Label) -> Result<Resolved<'g>, AliasError> {
    let mut label = requested.clone();
    let mut via = Vec::new();
    let mut seen = BTreeSet::new();
    loop {
        let base = label.base();
        let Some(decl) = graph.get(&base) else {
            return Err(AliasError::Missing { label });
        };
        if decl.kind != "alias" {
            return Ok(Resolved { decl, label, via });
        }
        if !seen.insert(base.clone()) {
            return Err(AliasError::Cycle { alias: base });
        }
        let actual = alias_actual(decl).ok_or_else(|| AliasError::NoActual {
            alias: label.clone(),
        })?;
        label = match (label.subtarget(), actual.subtarget()) {
            (Some(_), Some(_)) => {
                return Err(AliasError::ConflictingSubtarget {
                    label,
                    actual: actual.clone(),
                });
            }
            (Some(group), None) => with_subtarget(actual, group),
            (None, _) => actual.clone(),
        };
        via.push(base);
    }
}

/// Resolve a declaration's own base label (any output group on a reference to it
/// is ignored). Convenience for callers iterating graph declarations.
pub fn resolve_decl<'g>(
    graph: &'g TargetGraph,
    decl: &TargetDecl,
) -> Result<Resolved<'g>, AliasError> {
    resolve(graph, &decl.label.base())
}

fn with_subtarget(label: &Label, group: &str) -> Label {
    // Both parts come from validated labels. Never silently drop a selector.
    Label::parse(&format!("{label}[{group}]")).expect("valid base label and subtarget")
}

/// What a routed `deps`/`data` source contributes to its consumer.
#[derive(Debug, Clone, Copy)]
pub enum Producer<'g> {
    /// The source resolves to plain declared files (`filegroup`).
    SourceOnly,
    /// The source resolves to a concrete target that produces outputs.
    Generated(&'g TargetDecl),
    /// The source cannot be attributed: missing, a broken alias chain, or a test
    /// rule that produces no consumable output.
    Unidentifiable,
}

/// Attribute a routed source label to the concrete target that produces it.
///
/// The source's own output group does not change the producer, so only aliases
/// are interpreted here; an alias chain that is broken or ambiguous is
/// unidentifiable.
pub fn producer<'g>(graph: &'g TargetGraph, source: &Label) -> Producer<'g> {
    let Ok(resolved) = resolve(graph, &source.base()) else {
        return Producer::Unidentifiable;
    };
    match resolved.decl.kind.as_str() {
        "filegroup" => Producer::SourceOnly,
        "command_test" | "browser_test" => Producer::Unidentifiable,
        _ => Producer::Generated(resolved.decl),
    }
}

/// The runnable operations a target supports.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub check: bool,
    pub test: bool,
    pub build: bool,
}

impl Capabilities {
    /// Operation names in phase order (`check`, `test`, `build`).
    pub fn names(self) -> Vec<&'static str> {
        [
            (self.check, "check"),
            (self.test, "test"),
            (self.build, "build"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect()
    }

    /// Narrow a concrete target's operations to one selected output group.
    fn select(self, decl: &TargetDecl, group: Option<&str>) -> Capabilities {
        match group {
            None => self,
            Some(sub) if sub.starts_with("test:") => Capabilities {
                test: self.test,
                ..Capabilities::default()
            },
            Some("check") => Capabilities {
                build: self.check,
                ..Capabilities::default()
            },
            Some(sub) => Capabilities {
                build: self.build || has_build_script(decl, sub),
                ..Capabilities::default()
            },
        }
    }
}

/// Operations derived from a concrete declaration's rule kind and attributes.
/// Aliases have none of their own; see [`capabilities`].
pub fn rule_capabilities(decl: &TargetDecl) -> Capabilities {
    let non_empty = |attr: &str| {
        decl.attrs
            .string_list_opt(attr)
            .ok()
            .is_some_and(|v| !v.is_empty())
    };
    match decl.kind.as_str() {
        "cargo_workspace" => Capabilities {
            check: true,
            test: true,
            build: true,
        },
        "python_workspace" => Capabilities {
            check: true,
            test: non_empty("test"),
            build: decl.attrs.string_opt("wheel").ok().flatten().is_some() || non_empty("generate"),
        },
        "pnpm_workspace" | "npm_workspace" => {
            let mut caps = Capabilities::default();
            let Ok(Some(scripts)) = decl.attrs.dict_opt("scripts") else {
                return caps;
            };
            for (name, spec) in scripts {
                let Some(table) = spec.as_dict() else {
                    continue;
                };
                match table.get("kind").and_then(AttrValue::as_str) {
                    Some("test") => caps.test = true,
                    Some("build") => {
                        if matches!(name.as_str(), "check" | "typecheck") {
                            caps.check = true;
                        }
                        let has = |key: &str| {
                            table
                                .get(key)
                                .and_then(AttrValue::as_string_list)
                                .is_some_and(|v| !v.is_empty())
                        };
                        if has("outputs") || has("output_dirs") {
                            caps.build = true;
                        }
                    }
                    _ => {}
                }
            }
            caps
        }
        "command_test" | "browser_test" => Capabilities {
            test: true,
            ..Capabilities::default()
        },
        "genrule" => Capabilities {
            build: non_empty("outs") || non_empty("out_dirs"),
            ..Capabilities::default()
        },
        "nickel_eval" | "tar_pkg" | "oci_image" | "http_file" | "http_archive"
        | "github_repository" | "git_repository" | "patch_tree" | "overlay_tree" | "subtree" => {
            Capabilities {
                build: true,
                ..Capabilities::default()
            }
        }
        _ => Capabilities::default(),
    }
}

/// Whether a JS workspace declares `script_name` as a build script.
pub fn has_build_script(decl: &TargetDecl, script_name: &str) -> bool {
    if !matches!(decl.kind.as_str(), "pnpm_workspace" | "npm_workspace") {
        return false;
    }
    let Ok(Some(scripts)) = decl.attrs.dict_opt("scripts") else {
        return false;
    };
    scripts
        .get(script_name)
        .and_then(AttrValue::as_dict)
        .and_then(|table| table.get("kind"))
        .and_then(AttrValue::as_str)
        == Some("build")
}

/// Operations a declaration supports, looking through aliases.
///
/// For an alias this also returns the concrete target's base label, so callers
/// can drop an alias that duplicates an already-selected target. A broken alias
/// chain supports nothing.
pub fn capabilities(graph: &TargetGraph, decl: &TargetDecl) -> (Capabilities, Option<Label>) {
    if decl.kind != "alias" {
        return (rule_capabilities(decl), None);
    }
    match resolve_decl(graph, decl) {
        Ok(resolved) => (
            rule_capabilities(resolved.decl).select(resolved.decl, resolved.subtarget()),
            Some(resolved.decl.label.base()),
        ),
        Err(_) => (Capabilities::default(), None),
    }
}

/// CLI operation names for the effective target and output group.
pub fn supports(graph: &TargetGraph, decl: &TargetDecl) -> Vec<&'static str> {
    capabilities(graph, decl).0.names()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_loader::load_package_str;
    use anneal_rules::builtin_rules;

    fn graph(build: &str) -> TargetGraph {
        load_package_str("pkg", "pkg/BUILD", build, &builtin_rules()).unwrap()
    }

    fn l(s: &str) -> Label {
        Label::parse(s).unwrap()
    }

    const JS: &str = r#"
filegroup(name = "fg", srcs = ["a.txt"])
pnpm_workspace(name = "web", data = ["//pkg:fg"], scripts = {
    "build": {"kind": "build", "output_dirs": ["dist"]},
    "typecheck": {"kind": "build"},
    "unit": {"kind": "test"},
})
alias(name = "web_alias", actual = "//pkg:web")
alias(name = "web_build", actual = "//pkg:web[build]")
alias(name = "web_build2", actual = "//pkg:web_build")
alias(name = "web_typecheck", actual = "//pkg:web[typecheck]")
alias(name = "fg_alias", actual = "//pkg:fg")
command_test(name = "ct", deps = ["//pkg:fg"], cmd = "true")
"#;

    #[test]
    fn resolves_direct_and_chained_aliases_with_groups() {
        let g = graph(JS);
        let direct = resolve(&g, &l("//pkg:web")).unwrap();
        assert_eq!(direct.label, l("//pkg:web"));
        assert!(!direct.through_alias());

        let chained = resolve(&g, &l("//pkg:web_build2")).unwrap();
        assert_eq!(chained.label, l("//pkg:web[build]"));
        assert_eq!(chained.subtarget(), Some("build"));
        assert_eq!(
            chained.via,
            vec![l("//pkg:web_build2"), l("//pkg:web_build")]
        );

        let carried = resolve(&g, &l("//pkg:web_alias[unit]")).unwrap();
        assert_eq!(carried.label, l("//pkg:web[unit]"));
    }

    #[test]
    fn reports_conflicting_groups_and_missing_targets() {
        let g = graph(JS);
        assert_eq!(
            resolve(&g, &l("//pkg:web_build[unit]")).unwrap_err(),
            AliasError::ConflictingSubtarget {
                label: l("//pkg:web_build[unit]"),
                actual: l("//pkg:web[build]"),
            }
        );
        assert_eq!(
            resolve(&g, &l("//pkg:nope[x]")).unwrap_err(),
            AliasError::Missing {
                label: l("//pkg:nope[x]")
            }
        );
    }

    #[test]
    fn attributes_producers_through_aliases() {
        let g = graph(JS);
        assert!(matches!(
            producer(&g, &l("//pkg:fg_alias")),
            Producer::SourceOnly
        ));
        assert!(matches!(
            producer(&g, &l("//pkg:ct")),
            Producer::Unidentifiable
        ));
        assert!(matches!(
            producer(&g, &l("//pkg:missing")),
            Producer::Unidentifiable
        ));
        match producer(&g, &l("//pkg:web_build2[ignored]")) {
            Producer::Generated(decl) => assert_eq!(decl.label, l("//pkg:web")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn alias_capabilities_follow_the_pinned_group() {
        let g = graph(JS);
        let caps = |name: &str| {
            let decl = g.get(&l(name)).unwrap();
            capabilities(&g, decl)
        };
        assert_eq!(caps("//pkg:web").0.names(), vec!["check", "test", "build"]);
        assert_eq!(caps("//pkg:web").1, None);
        assert_eq!(
            caps("//pkg:web_alias").0.names(),
            vec!["check", "test", "build"]
        );
        assert_eq!(caps("//pkg:web_alias").1, Some(l("//pkg:web")));
        assert_eq!(caps("//pkg:web_build2").0.names(), vec!["build"]);
        assert_eq!(caps("//pkg:web_typecheck").0.names(), vec!["build"]);
        assert!(has_build_script(
            g.get(&l("//pkg:web")).unwrap(),
            "typecheck"
        ));
        assert!(!has_build_script(g.get(&l("//pkg:web")).unwrap(), "unit"));
    }

    #[test]
    fn alias_cycles_are_detected_at_the_reentered_alias() {
        let g = graph(
            r#"
alias(name = "a", actual = "//pkg:b")
alias(name = "b", actual = "//pkg:a")
"#,
        );
        assert_eq!(
            resolve(&g, &l("//pkg:a")).unwrap_err(),
            AliasError::Cycle {
                alias: l("//pkg:a")
            }
        );
    }
}
