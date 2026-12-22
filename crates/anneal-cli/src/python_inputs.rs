//! Verification already has the exact sandbox routes, including aliases,
//! filegroups and generated inputs. Compare those with nearby Python files.
//! This is advisory. Never add the discovered paths to the action graph.
use anneal_action::{Action, ArtifactKind};
use anneal_core::Label;
use anneal_loader::{
    build_file_rel_path, inspect_build_file, BuildFileResolution, TargetGraph, BUILD_FILE_NAME,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, VecDeque},
    fs,
    path::{Component, Path, PathBuf},
};

fn is_nested_package_boundary(dir: &Path) -> bool {
    if matches!(
        inspect_build_file(dir),
        Ok(BuildFileResolution::Found(_) | BuildFileResolution::Ambiguous)
    ) {
        return true;
    }
    dir.join("anneal.toml")
        .symlink_metadata()
        .is_ok_and(|m| m.is_file())
}

fn python_file(path: &Path) -> bool {
    path.file_name().is_some_and(|s| s == "py.typed")
        || matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("py" | "pyi")
        )
}

fn discovery_root(args: &[String]) -> Option<&Path> {
    let [flag, module, runner, rest @ ..] = args else {
        return None;
    };
    if flag != "-m" || module != "unittest" || runner != "discover" {
        return None;
    }
    match rest {
        [] => Some(Path::new("")),
        [start] if !start.starts_with('-') => Some(Path::new(start)),
        [flag, start] if flag == "-s" || flag == "--start-directory" => Some(Path::new(start)),
        _ => None, // Leave custom discovery and filtering to the runner.
    }
}

pub fn python(
    root: &Path,
    graph: &TargetGraph,
    label: &Label,
    actions: &[Action],
    warnings: &mut Vec<Value>,
) {
    let label = label.base();
    let Some(decl) = graph
        .get(&label)
        .filter(|d| d.kind == "python_workspace" && d.attrs.get("src").is_none())
    else {
        return;
    };
    let Some(action) = actions.first() else {
        return;
    };
    let Some(root) = root.canonicalize().ok() else {
        return;
    };
    let package = root.join(label.package());
    let mut covered = BTreeSet::new();
    let mut trees = BTreeSet::new();
    let mut seeds = BTreeSet::new();
    let mut sibling_sources = BTreeSet::new();
    let mut siblings = false;
    for other in graph
        .targets()
        .filter(|t| t.label.package() == label.package() && t.label != label)
    {
        if other.kind == "python_workspace" {
            siblings = true
        }
        if matches!(other.kind.as_str(), "python_workspace" | "filegroup") {
            for file in other.attrs.string_list_opt("srcs").unwrap_or_default() {
                sibling_sources.insert(PathBuf::from(file));
            }
        }
    }
    for input in action.inputs().values() {
        covered.insert(input.path.clone());
        if input.kind == ArtifactKind::Tree {
            trees.insert(input.path.clone());
        } else if python_file(&input.path) {
            let dir = input.path.parent().unwrap_or(Path::new(""));
            if !siblings && dir.starts_with("src") {
                seeds.insert(PathBuf::from("src"));
            } else if !dir.as_os_str().is_empty() {
                seeds.insert(dir.to_owned());
            }
        }
    }
    let discovery = discovery_root(decl.attrs.string_list_opt("test").unwrap_or_default());
    if let Some(dir) = discovery {
        seeds.insert(dir.to_path_buf());
    }
    let mut dirs: VecDeque<_> = seeds.into_iter().collect();
    let mut seen = BTreeSet::new();
    let mut budget = 4096;
    while let Some(dir) = dirs.pop_front() {
        if warnings.len() >= 64 || budget == 0 {
            return;
        }
        if dir.components().count() > 16
            || dir
                .components()
                .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
            || !seen.insert(dir.clone())
        {
            continue;
        }
        let absolute = package.join(&dir);
        if absolute.canonicalize().as_ref().ok() != Some(&absolute)
            || dir.ancestors().any(|p| {
                trees.contains(p)
                    || (!p.as_os_str().is_empty() && is_nested_package_boundary(&package.join(p)))
            })
        {
            continue;
        }
        let Ok(entries) = fs::read_dir(&absolute) else {
            continue;
        };
        let mut entries: Vec<_> = entries
            .take(budget + 1)
            .collect::<Result<_, _>>()
            .unwrap_or_default();
        if entries.len() > budget {
            return;
        }
        budget -= entries.len();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.')
                || matches!(
                    name.as_str(),
                    "__pycache__" | "node_modules" | "venv" | "build" | "dist" | "target"
                )
            {
                continue;
            }
            let file = dir.join(&name);
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if !dir.as_os_str().is_empty() || entry.path().join("__init__.py").is_file() {
                    dirs.push_back(file)
                }
                continue;
            }
            if !kind.is_file()
                || !python_file(&file)
                || covered.contains(&file)
                || sibling_sources.contains(&file)
            {
                continue;
            }
            let test = discovery.is_some_and(|d| file.starts_with(d))
                && name.starts_with("test")
                && name.ends_with(".py");
            if !test
                && (dir.as_os_str().is_empty()
                    || discovery == Some(Path::new("")) && !file.starts_with("src"))
            {
                continue;
            }
            let path = Path::new(label.package()).join(&file);
            let build = graph
                .build_file(label.package())
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    PathBuf::from(build_file_rel_path(label.package(), BUILD_FILE_NAME))
                });
            let reason = if test {
                " matches unittest discovery but"
            } else {
                ""
            };
            warnings.push(json!({"code":"undeclared_python_input","target":label.to_string(),"path":path,
                "message":format!("{}{reason} is absent from {label}'s sandbox. If intended, add {:?} to `srcs` in {}.",path.display(),file,build.display())}));
            if warnings.len() >= 64 {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_advise_for_understood_unittest_selection() {
        let parse = |s: &str| {
            discovery_root(&s.split_whitespace().map(str::to_string).collect::<Vec<_>>())
                .map(Path::to_owned)
        };
        assert_eq!(
            parse("-m unittest discover -s tests"),
            Some(PathBuf::from("tests"))
        );
        assert_eq!(parse("-m unittest discover -p special*"), None);
        assert_eq!(parse("-m unittest test_one"), None);
    }

    #[test]
    fn reports_build_anneal_path_respects_nested_build_anneal_and_ignores_build_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("py/src/pkg/build")).unwrap();
        fs::create_dir_all(root.join("py/src/nested")).unwrap();
        fs::write(
            root.join("py/BUILD.anneal"),
            "python_workspace(name = \"app\", srcs = [\"src/pkg/a.py\"])\n",
        )
        .unwrap();
        fs::write(root.join("py/src/pkg/a.py"), "X = 1\n").unwrap();
        // Undeclared sibling in the same package (which also has a `build/` dir).
        fs::write(root.join("py/src/pkg/extra.py"), "Y = 2\n").unwrap();
        // Nested package using BUILD.anneal must be excluded as a package boundary.
        fs::write(root.join("py/src/nested/BUILD.anneal"), "").unwrap();
        fs::write(root.join("py/src/nested/sub.py"), "Z = 3\n").unwrap();

        let graph = anneal_loader::load_workspace(root, &anneal_rules::builtin_rules()).unwrap();
        let label = Label::parse("//py:app").unwrap();
        let action = Action::builder("py_check", ["./run"])
            .source_input(
                "src/pkg/a.py",
                "src/pkg/a.py",
                anneal_core::Digest::of(b"X = 1\n"),
            )
            .build();

        let mut warnings = Vec::new();
        python(root, &graph, &label, &[action], &mut warnings);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0]["path"], "py/src/pkg/extra.py");
        let msg = warnings[0]["message"].as_str().unwrap();
        assert!(
            msg.contains("py/BUILD.anneal"),
            "expected diagnostic to cite py/BUILD.anneal, got: {msg}"
        );
    }
}
