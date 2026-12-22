//! Deterministic version resolution: one version per library name.
//!
//! Requirements come from the workspace manifest (root edges, owned by the
//! consumer) and from each selected library's own manifest. Each library
//! gets the newest version satisfying every requirement on it, except that a
//! preferred (previously locked) version is tried first, so `sync` is stable
//! and only `update` moves versions. A small backtracking search lowers a
//! version when a newer one would conflict; unresolvable conflicts and
//! cycles are errors that name every requirer.

use std::collections::{BTreeMap, BTreeSet};

use super::version::{Version, VersionReq};

/// A dependency edge: `alias` -> `library` constrained by `req`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requirement {
    pub library: String,
    pub req: VersionReq,
}

/// What the resolver may ask about available libraries.
pub trait Catalog {
    /// All available versions of `library` (any order). Unknown library: error.
    fn versions(&mut self, library: &str) -> Result<Vec<Version>, String>;
    /// The dependencies declared by `library@version`, keyed by alias.
    fn dependencies(
        &mut self,
        library: &str,
        version: &Version,
    ) -> Result<BTreeMap<String, Requirement>, String>;
}

/// A resolved graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// Workspace alias -> library name.
    pub roots: BTreeMap<String, String>,
    /// Library name -> (selected version, alias -> library name).
    pub libraries: BTreeMap<String, (Version, BTreeMap<String, String>)>,
}

const MAX_STEPS: usize = 20_000;

/// Resolve `roots` (workspace alias -> requirement) against `catalog`.
///
/// Depth-first search with backtracking, visiting undecided libraries in name
/// order and candidates preferred-first, then newest-first. The first
/// complete assignment wins, so results are deterministic.
pub fn resolve(
    roots: &BTreeMap<String, Requirement>,
    catalog: &mut dyn Catalog,
    prefer: &BTreeMap<String, Version>,
) -> Result<Resolution, String> {
    let mut search = Search {
        roots,
        catalog,
        prefer,
        steps: 0,
    };
    let mut selected = BTreeMap::new();
    search.solve(&mut selected).map_err(Fail::into_message)?;
    finish(roots, search.catalog, selected)
}

struct Search<'a> {
    roots: &'a BTreeMap<String, Requirement>,
    catalog: &'a mut dyn Catalog,
    prefer: &'a BTreeMap<String, Version>,
    steps: usize,
}

type Wanted = BTreeMap<String, Vec<(String, VersionReq)>>;

/// Why a branch of the search failed. Only conflicts backtrack: a catalog
/// error (unreadable source, content that no longer matches the lock,
/// invalid manifest) aborts resolution instead of silently selecting another
/// version.
enum Fail {
    Conflict(String),
    Fatal(String),
}

impl Fail {
    fn into_message(self) -> String {
        match self {
            Fail::Conflict(m) | Fail::Fatal(m) => m,
        }
    }
}

impl Search<'_> {
    /// Requirements from the roots and from every selected library.
    fn wanted(&mut self, selected: &BTreeMap<String, Version>) -> Result<Wanted, Fail> {
        let mut reqs: Wanted = BTreeMap::new();
        for (alias, r) in self.roots {
            reqs.entry(r.library.clone())
                .or_default()
                .push((format!("workspace (`@{alias}`)"), r.req.clone()));
        }
        for (lib, version) in selected {
            let deps = self
                .catalog
                .dependencies(lib, version)
                .map_err(Fail::Fatal)?;
            for (alias, r) in deps {
                reqs.entry(r.library)
                    .or_default()
                    .push((format!("{lib}@{version} (`@{alias}`)"), r.req));
            }
        }
        Ok(reqs)
    }

    fn solve(&mut self, selected: &mut BTreeMap<String, Version>) -> Result<(), Fail> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return Err(Fail::Fatal(format!(
                "library resolution gave up after {MAX_STEPS} steps; pin versions in the workspace manifest"
            )));
        }
        let wanted = self.wanted(selected)?;
        for (lib, version) in selected.iter() {
            let reqs = wanted.get(lib).map(Vec::as_slice).unwrap_or_default();
            if !reqs.iter().all(|(_, r)| r.matches(version)) {
                let available = self.available(lib)?;
                return Err(Fail::Conflict(conflict(lib, reqs, &available)));
            }
        }
        let Some((lib, reqs)) = wanted.iter().find(|(lib, _)| !selected.contains_key(*lib)) else {
            return Ok(());
        };
        let available = self.available(lib)?;
        let mut candidates: Vec<&Version> = available
            .iter()
            .rev()
            .filter(|v| reqs.iter().all(|(_, r)| r.matches(v)))
            .collect();
        if let Some(pos) = self
            .prefer
            .get(lib)
            .and_then(|p| candidates.iter().position(|v| *v == p))
        {
            let preferred = candidates.remove(pos);
            candidates.insert(0, preferred);
        }
        if candidates.is_empty() {
            return Err(Fail::Conflict(conflict(lib, reqs, &available)));
        }
        let mut first_err = None;
        for candidate in candidates {
            selected.insert(lib.clone(), candidate.clone());
            match self.solve(selected) {
                Ok(()) => return Ok(()),
                Err(Fail::Fatal(e)) => return Err(Fail::Fatal(e)),
                Err(Fail::Conflict(e)) => {
                    first_err.get_or_insert(e);
                }
            }
            selected.remove(lib);
        }
        Err(Fail::Conflict(first_err.unwrap_or_default()))
    }

    fn available(&mut self, lib: &str) -> Result<Vec<Version>, Fail> {
        let mut available = self.catalog.versions(lib).map_err(Fail::Fatal)?;
        available.sort();
        available.dedup();
        Ok(available)
    }
}

fn conflict(lib: &str, wanted: &[(String, VersionReq)], available: &[Version]) -> String {
    let mut msg = format!("no version of library `{lib}` satisfies every requirement:");
    for (who, req) in wanted {
        msg.push_str(&format!("\n  {who} requires {req}"));
    }
    if available.is_empty() {
        msg.push_str("\n  no versions are available");
    } else {
        let list: Vec<String> = available.iter().map(ToString::to_string).collect();
        msg.push_str(&format!("\n  available: {}", list.join(", ")));
    }
    msg
}

fn finish(
    roots: &BTreeMap<String, Requirement>,
    catalog: &mut dyn Catalog,
    selected: BTreeMap<String, Version>,
) -> Result<Resolution, String> {
    let mut libraries = BTreeMap::new();
    for (lib, version) in &selected {
        let deps = catalog
            .dependencies(lib, version)?
            .into_iter()
            .map(|(alias, r)| (alias, r.library))
            .collect();
        libraries.insert(lib.clone(), (version.clone(), deps));
    }
    let resolution = Resolution {
        roots: roots
            .iter()
            .map(|(alias, r)| (alias.clone(), r.library.clone()))
            .collect(),
        libraries,
    };
    if let Some(cycle) = find_cycle(&resolution) {
        return Err(format!(
            "library dependency cycle: {}; libraries must form a DAG",
            cycle.join(" -> ")
        ));
    }
    Ok(resolution)
}

fn find_cycle(res: &Resolution) -> Option<Vec<String>> {
    fn visit(
        res: &Resolution,
        lib: &str,
        stack: &mut Vec<String>,
        done: &mut BTreeSet<String>,
    ) -> Option<Vec<String>> {
        if let Some(pos) = stack.iter().position(|l| l == lib) {
            let mut cycle = stack[pos..].to_vec();
            cycle.push(lib.to_owned());
            return Some(
                cycle
                    .into_iter()
                    .map(|l| match res.libraries.get(&l) {
                        Some((v, _)) => format!("{l}@{v}"),
                        None => l,
                    })
                    .collect(),
            );
        }
        if !done.insert(lib.to_owned()) {
            return None;
        }
        stack.push(lib.to_owned());
        if let Some((_, deps)) = res.libraries.get(lib) {
            for dep in deps.values() {
                if let Some(c) = visit(res, dep, stack, done) {
                    return Some(c);
                }
            }
        }
        stack.pop();
        None
    }
    let mut done = BTreeSet::new();
    for lib in res.libraries.keys() {
        if let Some(c) = visit(res, lib, &mut Vec::new(), &mut done) {
            return Some(c);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// library -> version -> [(alias, library, req)]
    type Dependency = (&'static str, &'static str, &'static str);
    struct Fake(BTreeMap<&'static str, BTreeMap<&'static str, Vec<Dependency>>>);

    impl Catalog for Fake {
        fn versions(&mut self, library: &str) -> Result<Vec<Version>, String> {
            let vs = self.0.get(library).ok_or(format!("unknown {library}"))?;
            Ok(vs.keys().map(|v| Version::parse(v).unwrap()).collect())
        }
        fn dependencies(
            &mut self,
            library: &str,
            version: &Version,
        ) -> Result<BTreeMap<String, Requirement>, String> {
            let deps = &self.0[library][version.to_string().as_str()];
            Ok(deps
                .iter()
                .map(|(alias, lib, req)| {
                    (
                        (*alias).to_owned(),
                        Requirement {
                            library: (*lib).to_owned(),
                            req: VersionReq::parse(req).unwrap(),
                        },
                    )
                })
                .collect())
        }
    }

    fn catalog() -> Fake {
        Fake(BTreeMap::from([
            (
                "shell_kit",
                BTreeMap::from([("1.0.0", vec![]), ("1.1.0", vec![]), ("2.0.0", vec![])]),
            ),
            (
                "web_rules",
                BTreeMap::from([
                    ("2.0.0", vec![("shell", "shell_kit", "^1.0")]),
                    ("2.1.0", vec![("shell", "shell_kit", "^1.1")]),
                ]),
            ),
            (
                "cyc_a",
                BTreeMap::from([("1.0.0", vec![("b", "cyc_b", "1")])]),
            ),
            (
                "cyc_b",
                BTreeMap::from([("1.0.0", vec![("a", "cyc_a", "1")])]),
            ),
        ]))
    }

    fn roots(items: &[(&str, &str, &str)]) -> BTreeMap<String, Requirement> {
        items
            .iter()
            .map(|(alias, lib, req)| {
                (
                    (*alias).to_owned(),
                    Requirement {
                        library: (*lib).to_owned(),
                        req: VersionReq::parse(req).unwrap(),
                    },
                )
            })
            .collect()
    }

    /// A catalog whose `web_rules 2.0.0` cannot be read (changed content).
    struct Broken(Fake);

    impl Catalog for Broken {
        fn versions(&mut self, library: &str) -> Result<Vec<Version>, String> {
            self.0.versions(library)
        }
        fn dependencies(
            &mut self,
            library: &str,
            version: &Version,
        ) -> Result<BTreeMap<String, Requirement>, String> {
            if library == "web_rules" && version.to_string() == "2.0.0" {
                return Err("content of `web_rules` 2.0.0 changed since it was locked".into());
            }
            self.0.dependencies(library, version)
        }
    }

    #[test]
    fn catalog_errors_abort_instead_of_backtracking() {
        let prefer = BTreeMap::from([("web_rules".to_owned(), Version::parse("2.0.0").unwrap())]);
        let err = resolve(
            &roots(&[("web", "web_rules", "^2")]),
            &mut Broken(catalog()),
            &prefer,
        )
        .unwrap_err();
        assert!(err.contains("changed since it was locked"), "{err}");
    }

    #[test]
    fn newest_compatible_and_lock_preference() {
        let r = resolve(
            &roots(&[("web", "web_rules", "^2")]),
            &mut catalog(),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(r.libraries["web_rules"].0.to_string(), "2.1.0");
        assert_eq!(r.libraries["shell_kit"].0.to_string(), "1.1.0");
        let prefer = BTreeMap::from([
            ("web_rules".to_owned(), Version::parse("2.0.0").unwrap()),
            ("shell_kit".to_owned(), Version::parse("1.0.0").unwrap()),
        ]);
        let r = resolve(
            &roots(&[("web", "web_rules", "^2")]),
            &mut catalog(),
            &prefer,
        )
        .unwrap();
        assert_eq!(r.libraries["web_rules"].0.to_string(), "2.0.0");
        assert_eq!(r.libraries["shell_kit"].0.to_string(), "1.0.0");
    }

    #[test]
    fn consumer_pin_lowers_transitive_choice_or_conflicts() {
        let r = resolve(
            &roots(&[("web", "web_rules", "^2"), ("shell", "shell_kit", "=1.0.0")]),
            &mut catalog(),
            &BTreeMap::new(),
        )
        .unwrap();
        // web_rules 2.1.0 needs ^1.1, so the resolver settles on 2.0.0.
        assert_eq!(r.libraries["web_rules"].0.to_string(), "2.0.0");
        assert_eq!(r.libraries["shell_kit"].0.to_string(), "1.0.0");
        let err = resolve(
            &roots(&[
                ("web", "web_rules", "=2.1.0"),
                ("shell", "shell_kit", "=1.0.0"),
            ]),
            &mut catalog(),
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert!(err.contains("no version of library `shell_kit`"), "{err}");
        assert!(
            err.contains("web_rules@2.1.0 (`@shell`) requires ^1.1"),
            "{err}"
        );
        assert!(
            err.contains("workspace (`@shell`) requires =1.0.0"),
            "{err}"
        );
    }

    #[test]
    fn cycles_are_rejected() {
        let err = resolve(
            &roots(&[("a", "cyc_a", "1")]),
            &mut catalog(),
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert!(
            err.contains("cyc_a@1.0.0 -> cyc_b@1.0.0 -> cyc_a@1.0.0"),
            "{err}"
        );
    }
}
