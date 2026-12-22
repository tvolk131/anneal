//! Read-only Python test suggestions for unconfigured `pyproject.toml` repos.

use std::collections::{BTreeSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::{fs, io::Read};
use toml::Value;

use super::{coverage, Test};

pub(super) fn suggest(
    dir: &Path,
    changed: &[PathBuf],
    line: Option<u32>,
    evidence: &mut Option<coverage::Coverage>,
) -> Vec<Test> {
    let Some(doc) = read_pyproject(dir) else {
        return Vec::new();
    };
    suggest_with_doc(dir, &doc, changed, line, evidence)
}

pub(super) fn suggest_with_doc(
    dir: &Path,
    doc: &Value,
    changed: &[PathBuf],
    line: Option<u32>,
    evidence: &mut Option<coverage::Coverage>,
) -> Vec<Test> {
    let (pt, ev, start, tps, mut unittest_tests) = if let Some((ev, tps)) = detect_pytest(dir, doc)
    {
        if changed.is_empty() {
            return vec![full_cmd(true, ev, None)];
        }
        (true, ev, None, tps, None)
    } else if let Some((start, tests)) = detect_unittest(dir, false) {
        (false, "", start, Vec::new(), Some(tests))
    } else {
        return Vec::new();
    };
    let full = || full_cmd(pt, ev, start);
    if changed.is_empty() {
        return vec![full()];
    }
    if pt {
        *evidence = coverage::find(dir, changed, line, coverage::Format::Pytest, |path| {
            safe_rel(Path::new(path)).is_some() && runnable(dir, path, pt, start, &tps)
        });
    }
    let rels: BTreeSet<_> = changed
        .iter()
        .filter_map(|p| safe_rel(p))
        .filter(|r| walk(dir, r, None))
        .collect();
    let edited: BTreeSet<_> = rels
        .iter()
        .filter(|r| runnable(dir, r, pt, start, &tps))
        .cloned()
        .collect();
    if let Some(paths) = evidence
        .as_ref()
        .and_then(|c| c.targets(changed, &edited, 4))
    {
        let mut argv = vec!["pytest".to_owned()];
        argv.extend(paths);
        return vec![
            Test::new(argv, "pytest files selected using coverage.json").with_scope("focused"),
            full(),
        ];
    }
    let edited: Vec<_> = edited.into_iter().collect();
    if let Some(cmd) = target_cmd(dir, pt, start, &edited, None) {
        return vec![cmd, full()];
    }
    // Defer the bounded pytest directory walk until coverage and edited-test
    // paths did not already determine the focused command.
    let tests = match unittest_tests.take() {
        Some(tests) => tests,
        None => scan_pytest_tests(dir, &tps),
    };
    let (mut hits, mut srcs) = (BTreeSet::new(), BTreeSet::new());
    for rel in &rels {
        let m = match_source(rel, &tests, pt);
        if !m.is_empty() {
            srcs.insert(rel.as_str());
            hits.extend(m);
        }
    }
    let (hits, srcs): (Vec<_>, Vec<_>) = (hits.into_iter().collect(), srcs.into_iter().collect());
    match target_cmd(dir, pt, start, &hits, Some(&srcs)) {
        Some(cmd) => vec![cmd, full()],
        None => vec![full()],
    }
}

fn scan_pytest_tests(dir: &Path, tps: &[String]) -> Vec<String> {
    let mut found = if !tps.is_empty() {
        scan(dir, tps, true, false, 6)
    } else {
        let roots: Vec<_> = ["tests", "test"]
            .into_iter()
            .filter(|r| walk(dir, r, Some(true)))
            .map(str::to_owned)
            .collect();
        if !roots.is_empty() {
            let mut f = scan(dir, &[String::new()], true, false, 0);
            f.extend(scan(dir, &roots, true, false, 6));
            f
        } else {
            let f = scan(dir, &[String::new()], true, false, 0);
            if f.is_empty() {
                scan(dir, &[String::new()], true, false, 6)
            } else {
                f
            }
        }
    };
    found.sort();
    found.dedup();
    found
}

pub(super) fn read_pyproject(dir: &Path) -> Option<Value> {
    if !walk(dir, "pyproject.toml", Some(false)) {
        return None;
    }
    read_lim(&dir.join("pyproject.toml"), 256 * 1024)?
        .parse::<Value>()
        .ok()
        .filter(Value::is_table)
}

pub(super) fn dependency_only_doc(dir: &Path, doc: &Value) -> bool {
    doc.get("tool").and_then(|v| v.get("pytest")).is_none()
        && [
            "tests",
            "test",
            "pytest.ini",
            "setup.cfg",
            "conftest.py",
            "tox.ini",
        ]
        .iter()
        .all(|p| dir.join(p).symlink_metadata().is_err())
        && scan(dir, &[String::new()], true, false, 0).is_empty()
}

fn detect_pytest(dir: &Path, doc: &Value) -> Option<(&'static str, Vec<String>)> {
    let g = |p: &[&str]| p.iter().try_fold(doc, |v, k| v.get(*k));
    if let Some(pt) = g(&["tool", "pytest"]).and_then(Value::as_table) {
        let ini = pt.get("ini_options").and_then(Value::as_table);
        let ev = if ini.is_some() {
            "pyproject.toml [tool.pytest.ini_options]"
        } else {
            "pyproject.toml [tool.pytest]"
        };
        let raw = ini
            .and_then(|t| t.get("testpaths"))
            .or_else(|| pt.get("testpaths"));
        let vals: Vec<_> = match raw {
            Some(Value::String(s)) => s.split_whitespace().collect(),
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let tps: BTreeSet<_> = vals
            .into_iter()
            .filter_map(|s| safe_rel(Path::new(s)))
            .filter(|r| walk(dir, r, Some(true)))
            .collect();
        return Some((ev, tps.into_iter().collect()));
    }
    let req = |s: &str| {
        let s = s.trim_start();
        let n = s
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || b"-_.".contains(b))
            .count();
        s[..n].eq_ignore_ascii_case("pytest")
    };
    let arr = |v: &Value| {
        v.as_array()
            .is_some_and(|a| a.iter().filter_map(Value::as_str).any(req))
    };
    let tbl = |v: &Value| v.as_table().is_some_and(|t| t.values().any(arr));
    let key = |v: &Value| {
        v.as_table()
            .is_some_and(|t| t.keys().any(|k| k.eq_ignore_ascii_case("pytest")))
    };
    let sub = |v: &Value, f: &dyn Fn(&Value) -> bool| {
        v.as_table()
            .is_some_and(|t| t.values().any(|x| x.get("dependencies").is_some_and(f)))
    };
    let ev = if g(&["project", "dependencies"]).is_some_and(arr) {
        "pyproject.toml [project.dependencies]"
    } else if g(&["project", "optional-dependencies"]).is_some_and(tbl) {
        "pyproject.toml [project.optional-dependencies]"
    } else if g(&["dependency-groups"]).is_some_and(tbl) {
        "pyproject.toml [dependency-groups]"
    } else if g(&["tool", "poetry", "dependencies"]).is_some_and(key)
        || g(&["tool", "poetry", "dev-dependencies"]).is_some_and(key)
        || g(&["tool", "poetry", "group"]).is_some_and(|v| sub(v, &key))
    {
        "pyproject.toml [tool.poetry]"
    } else if g(&["tool", "pdm", "dev-dependencies"]).is_some_and(tbl) {
        "pyproject.toml [tool.pdm.dev-dependencies]"
    } else if g(&["tool", "uv", "dev-dependencies"]).is_some_and(arr) {
        "pyproject.toml [tool.uv]"
    } else if g(&["tool", "hatch", "envs"]).is_some_and(|v| sub(v, &arr)) {
        "pyproject.toml [tool.hatch]"
    } else if let Some(ev) = setup_cfg_pytest(dir, req) {
        ev
    } else {
        [
            "pytest.ini",
            "conftest.py",
            "tests/conftest.py",
            "test/conftest.py",
        ]
        .into_iter()
        .find(|p| walk(dir, p, Some(false)))?
    };
    Some((ev, Vec::new()))
}

// Setuptools projects can keep only their build backend in pyproject.toml.
// Look for an explicit runner declaration without importing setup.py.
fn setup_cfg_pytest(dir: &Path, is_pytest: impl Fn(&str) -> bool) -> Option<&'static str> {
    if !walk(dir, "setup.cfg", Some(false)) {
        return None;
    }
    let contents = read_lim(&dir.join("setup.cfg"), 256 * 1024)?;
    let mut extras = false;
    for line in contents.lines().map(str::trim) {
        if line.starts_with('[') {
            if line.eq_ignore_ascii_case("[tool:pytest]") {
                return Some("setup.cfg [tool:pytest]");
            }
            extras = line.eq_ignore_ascii_case("[options.extras_require]");
        } else if extras && !line.starts_with(['#', ';']) {
            let value = match line.split_once('=') {
                Some((key, value))
                    if key
                        .trim()
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) =>
                {
                    value
                }
                _ => line,
            };
            if is_pytest(value) {
                return Some("setup.cfg [options.extras_require]");
            }
        }
    }
    None
}

fn detect_unittest(
    dir: &Path,
    check_pytest_markers: bool,
) -> Option<(Option<&'static str>, Vec<String>)> {
    if check_pytest_markers
        && [
            "pytest.ini",
            "conftest.py",
            "tests/conftest.py",
            "test/conftest.py",
        ]
        .iter()
        .any(|p| walk(dir, p, Some(false)))
    {
        return None;
    }
    let (mut root, mut plain) = (scan(dir, &[String::new()], false, false, 0), None);
    for name in ["tests", "test"] {
        if !walk(dir, name, Some(true)) {
            continue;
        }
        let found = scan(dir, &[name.to_owned()], false, true, 6);
        if !found.is_empty() {
            if walk(dir, &format!("{name}/__init__.py"), Some(false)) {
                root.extend(found);
            } else if plain.is_none() {
                plain = Some((name, found));
            }
        }
    }
    let (start, mut tests) = if !root.is_empty() {
        (None, root)
    } else {
        let (s, t) = plain?;
        (Some(s), t)
    };
    tests.sort();
    tests.dedup();
    let mut has_ut = false;
    for rel in tests.iter().take(32) {
        let Some(text) = read_lim(&dir.join(rel), 16 * 1024) else {
            continue;
        };
        let (mut ut, mut pt) = (false, false);
        for l in text
            .lines()
            .map(|l| l.split('#').next().unwrap_or("").trim())
        {
            if let Some(r) = l.strip_prefix("from ") {
                let m = r.split_whitespace().next().unwrap_or("");
                pt |= m == "pytest" || m.starts_with("pytest.");
                if m == "unittest" {
                    let imp = r.split_once(" import ").map_or("", |(_, x)| x).trim();
                    ut |= imp.starts_with('(')
                        || imp
                            .split(',')
                            .any(|s| !matches!(s.split_whitespace().next(), None | Some("mock")));
                } else {
                    ut |= m.starts_with("unittest.") && m != "unittest.mock";
                }
            } else if let Some(r) = l.strip_prefix("import ") {
                for it in r
                    .split(',')
                    .map(|s| s.split_whitespace().next().unwrap_or(""))
                {
                    pt |= it == "pytest" || it.starts_with("pytest.");
                    ut |=
                        it == "unittest" || (it.starts_with("unittest.") && it != "unittest.mock");
                }
            }
        }
        if pt {
            return None;
        }
        has_ut |= ut
            && (text.contains("TestCase")
                || text.contains("unittest.main")
                || !text.contains("unittest.mock"));
    }
    has_ut.then_some((start, tests))
}

fn scan(dir: &Path, roots: &[String], pt: bool, init: bool, max_d: usize) -> Vec<String> {
    let (mut q, mut seen, mut out, mut budget) = (
        roots
            .iter()
            .cloned()
            .map(|r| (r, 0usize))
            .collect::<VecDeque<_>>(),
        BTreeSet::new(),
        Vec::new(),
        1024usize,
    );
    while let Some((rel, d)) = q.pop_front() {
        if budget == 0 || out.len() >= 256 || !seen.insert(rel.clone()) {
            continue;
        }
        let abs = if rel.is_empty() {
            dir.to_path_buf()
        } else {
            dir.join(&rel)
        };
        let Ok(rd) = fs::read_dir(&abs) else { continue };
        let mut ents: Vec<_> = rd.take(budget).filter_map(Result::ok).collect();
        budget = budget.saturating_sub(ents.len());
        ents.sort_by_cached_key(|e| e.file_name());
        for e in ents {
            let (Ok(name), Ok(ft)) = (e.file_name().into_string(), e.file_type()) else {
                continue;
            };
            if !safe_comp(&name) {
                continue;
            }
            let child = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if ft.is_dir() && d < max_d {
                let c = abs.join(&name);
                if !nested(&c) && (!init || (ident(&name) && is_file(&c.join("__init__.py")))) {
                    q.push_back((child, d + 1));
                }
            } else if ft.is_file() && name.strip_suffix(".py").is_some_and(|s| test_stem(s, pt)) {
                out.push(child);
                if out.len() >= 256 {
                    break;
                }
            }
        }
    }
    out
}

fn read_lim(p: &Path, lim: u64) -> Option<String> {
    let mut s = String::new();
    fs::File::open(p)
        .ok()?
        .take(lim)
        .read_to_string(&mut s)
        .ok()?;
    Some(s)
}

fn is_file(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}
fn nested(d: &Path) -> bool {
    [
        "pyproject.toml",
        "setup.py",
        "setup.cfg",
        "Cargo.toml",
        "package.json",
        "go.mod",
    ]
    .iter()
    .any(|m| is_file(&d.join(m)))
}
fn ident(s: &str) -> bool {
    let mut c = s.chars();
    c.next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && c.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}
fn test_stem(s: &str, pt: bool) -> bool {
    ident(s) && s.len() > 5 && (s.starts_with("test_") || (pt && s.ends_with("_test")))
}
fn safe_comp(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(['.', '-'])
        && !s.contains("::")
        && !s.chars().any(char::is_control)
        && !matches!(
            s,
            "__pycache__"
                | "node_modules"
                | "venv"
                | "env"
                | "build"
                | "dist"
                | "target"
                | "site-packages"
                | "htmlcov"
        )
}

fn safe_rel(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(o) => parts.push(o.to_str().filter(|s| safe_comp(s))?),
            _ => return None,
        }
    }
    (!parts.is_empty() && parts.len() <= 8).then(|| parts.join("/"))
}

fn walk(dir: &Path, rel: &str, want: Option<bool>) -> bool {
    let (mut cur, mut it) = (dir.to_path_buf(), rel.split('/').peekable());
    while let Some(part) = it.next() {
        cur.push(part);
        if it.peek().is_none() {
            return match want {
                None => true,
                Some(true) => fs::symlink_metadata(&cur).is_ok_and(|m| m.is_dir()) && !nested(&cur),
                Some(false) => is_file(&cur),
            };
        }
        match fs::symlink_metadata(&cur) {
            Ok(m) if !m.is_dir() || nested(&cur) => return false,
            Err(_) if want.is_some() => return false,
            _ => {}
        }
    }
    false
}

fn pkg_parents(dir: &Path, rel: &str) -> bool {
    let (mut cur, mut it) = (dir.to_path_buf(), rel.split('/').peekable());
    while let Some(p) = it.next() {
        if it.peek().is_none() {
            break;
        }
        cur.push(p);
        if !ident(p) || !is_file(&cur.join("__init__.py")) {
            return false;
        }
    }
    true
}

fn runnable(dir: &Path, rel: &str, pt: bool, start: Option<&str>, tps: &[String]) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    if !name.strip_suffix(".py").is_some_and(|s| test_stem(s, pt)) || !walk(dir, rel, Some(false)) {
        return false;
    }
    if pt {
        tps.is_empty()
            || tps.iter().any(|t| {
                rel.strip_prefix(t)
                    .is_some_and(|r| r.is_empty() || r.starts_with('/'))
            })
    } else if let Some(s) = start {
        rel.strip_prefix(s)
            .and_then(|r| r.strip_prefix('/'))
            .is_some_and(|r| pkg_parents(&dir.join(s), r))
    } else {
        pkg_parents(dir, rel)
    }
}

fn match_source(src: &str, tests: &[String], pt: bool) -> Vec<String> {
    let Some(stem) = src.rsplit('/').next().and_then(|f| f.strip_suffix(".py")) else {
        return Vec::new();
    };
    if !ident(stem)
        || stem.starts_with("__")
        || matches!(stem, "conftest" | "setup")
        || test_stem(stem, pt)
    {
        return Vec::new();
    }
    let find = |n: &str| -> Vec<_> {
        tests
            .iter()
            .filter(|t| {
                let s = t
                    .rsplit('/')
                    .next()
                    .and_then(|f| f.strip_suffix(".py"))
                    .unwrap_or("");
                s.strip_prefix("test_") == Some(n) || (pt && s.strip_suffix("_test") == Some(n))
            })
            .cloned()
            .collect()
    };
    let mut hits = find(stem);
    if hits.is_empty() {
        if let Some(p) = stem.strip_prefix('_').filter(|s| s.len() >= 2) {
            hits = find(p);
        }
    }
    if hits.len() > 1 {
        fn par(p: &str) -> Option<&str> {
            p.rsplit_once('/')
                .map(|(d, _)| d.rsplit('/').next().unwrap_or(d))
        }
        if let Some(sp) = par(src) {
            let narrow: Vec<_> = hits
                .iter()
                .filter(|t| par(t) == Some(sp))
                .cloned()
                .collect();
            if !narrow.is_empty() {
                return narrow;
            }
        }
    }
    hits
}

fn full_cmd(pytest: bool, evidence: &str, start: Option<&str>) -> Test {
    if pytest {
        return Test::new(vec!["pytest".into()], &format!("pytest suite ({evidence})"))
            .with_scope("full");
    }
    let mut argv = vec![
        "python3".into(),
        "-m".into(),
        "unittest".into(),
        "discover".into(),
    ];
    if let Some(dir) = start {
        argv.extend(["-s".into(), dir.to_owned()]);
    }
    Test::new(argv, "unittest discovery based on test imports").with_scope("full")
}

fn target_cmd(
    dir: &Path,
    pt: bool,
    start: Option<&str>,
    targets: &[String],
    srcs: Option<&[&str]>,
) -> Option<Test> {
    if targets.is_empty() || targets.len() > 4 {
        return None;
    }
    let (mut argv, kind) = if pt {
        (vec!["pytest".to_owned()], "pytest")
    } else {
        (
            ["python3", "-m", "unittest"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            "unittest",
        )
    };
    if pt || targets.iter().all(|t| pkg_parents(dir, t)) {
        argv.extend(targets.iter().cloned());
    } else if targets.len() == 1 {
        argv.extend(
            [
                "discover",
                "-s",
                start?,
                "-p",
                targets[0].rsplit('/').next()?,
            ]
            .into_iter()
            .map(str::to_owned),
        );
    } else {
        return None;
    }
    let reason = match (targets, srcs) {
        ([t], None) => format!("edited {kind} test module {t}"),
        (ts, None) => format!("edited {kind} test modules: {}", ts.join(", ")),
        ([t], Some([s])) => format!("test module {t} matches edited source {s}"),
        (ts, Some(ss)) => format!(
            "test modules {} match edited sources {}",
            ts.join(", "),
            ss.join(", ")
        ),
    };
    let mut test = Test::new(argv, &reason).with_scope("focused");
    test.heuristic = srcs.is_some();
    Some(test)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn suggest(dir: &Path, changed: &[PathBuf]) -> Vec<Test> {
        super::suggest(dir, changed, None, &mut None)
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    #[test]
    fn click_style_pytest_overview_edited_and_source_match() {
        let tmp = tempdir().unwrap();
        let d = tmp.path();
        write(
            d,
            "pyproject.toml",
            "[project]\nname = \"click\"\n\n[dependency-groups]\ndev = [{include-group = \"tests\"}]\ntests = [\"pytest\"]\n\n[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\nfilterwarnings = [\"error\"]\n",
        );
        write(d, "src/click/parser.py", "");
        write(d, "src/click/_compat.py", "");
        write(d, "src/click/core.py", "");
        write(d, "tests/conftest.py", "");
        write(d, "tests/test_basic.py", "def test_ok(): pass\n");
        write(d, "tests/test_parser.py", "def test_p(): pass\n");
        write(d, "tests/test_compat.py", "def test_c(): pass\n");
        write(d, "tests/typing/typing_options.py", "");

        assert_eq!(suggest(d, &[]).len(), 1);
        assert_eq!(suggest(d, &[])[0].argv, vec!["pytest"]);

        let edited = suggest(d, &[PathBuf::from("tests/test_basic.py")]);
        assert_eq!(edited.len(), 2);
        assert_eq!(edited[0].argv, vec!["pytest", "tests/test_basic.py"]);
        assert_eq!(edited[1].argv, vec!["pytest"]);

        let src = suggest(d, &[PathBuf::from("src/click/parser.py")]);
        assert_eq!(src[0].argv, vec!["pytest", "tests/test_parser.py"]);
        assert_eq!(src[1].argv, vec!["pytest"]);

        let priv_src = suggest(d, &[PathBuf::from("src/click/_compat.py")]);
        assert_eq!(priv_src[0].argv, vec!["pytest", "tests/test_compat.py"]);

        assert_eq!(suggest(d, &[PathBuf::from("src/click/core.py")]).len(), 1);
        assert_eq!(
            suggest(
                d,
                &[
                    PathBuf::from("tests/conftest.py"),
                    PathBuf::from("tests/typing/typing_options.py"),
                ],
            )
            .len(),
            1
        );
    }

    #[test]
    fn pytest_dependency_evidence_and_no_false_positives() {
        let tmp = tempdir().unwrap();
        write(
            tmp.path(),
            "pyproject.toml",
            "[project.optional-dependencies]\ndev = [\"pytest>=8.0\"]\n",
        );
        assert_eq!(suggest(tmp.path(), &[])[0].argv, vec!["pytest"]);

        let tmp2 = tempdir().unwrap();
        write(
            tmp2.path(),
            "pyproject.toml",
            "[project.optional-dependencies]\ndev = [\"pytest-cov>=5\"]\n",
        );
        write(tmp2.path(), "tests/test_a.py", "def test_a(): pass\n");
        assert!(suggest(tmp2.path(), &[]).is_empty());
    }

    #[test]
    fn unittest_discovery_with_supporting_evidence_and_rejects_mock_only() {
        let tmp = tempdir().unwrap();
        let d = tmp.path();
        write(d, "pyproject.toml", "[project]\nname = \"demo\"\n");
        write(d, "src/demo/calc.py", "");
        write(
            d,
            "tests/test_calc.py",
            "import unittest\nclass T(unittest.TestCase):\n    def test_a(self): pass\n",
        );
        assert_eq!(
            suggest(d, &[])[0].argv,
            vec!["python3", "-m", "unittest", "discover", "-s", "tests"]
        );
        let matched = suggest(d, &[PathBuf::from("src/demo/calc.py")]);
        assert_eq!(matched.len(), 2);
        assert_eq!(
            matched[0].argv,
            vec![
                "python3",
                "-m",
                "unittest",
                "discover",
                "-s",
                "tests",
                "-p",
                "test_calc.py"
            ]
        );

        let mock_only = tempdir().unwrap();
        write(
            mock_only.path(),
            "pyproject.toml",
            "[project]\nname = \"demo\"\n",
        );
        write(
            mock_only.path(),
            "tests/test_calc.py",
            "from unittest.mock import patch\ndef test_a(): pass\n",
        );
        assert!(suggest(mock_only.path(), &[]).is_empty());
    }

    #[test]
    fn guards_against_unsafe_paths_nested_projects_and_symlinks() {
        let tmp = tempdir().unwrap();
        let d = tmp.path();
        write(d, "pyproject.toml", "[tool.pytest.ini_options]\n");
        write(d, "tests/http/test_client.py", "def test_h(): pass\n");
        write(d, "tests/rpc/test_client.py", "def test_r(): pass\n");
        write(
            d,
            "examples/sub/pyproject.toml",
            "[project]\nname = \"sub\"\n",
        );
        write(d, "examples/sub/tests/test_sub.py", "def test_s(): pass\n");

        let disambig = suggest(d, &[PathBuf::from("src/pkg/http/client.py")]);
        assert_eq!(
            disambig[0].argv,
            vec!["pytest", "tests/http/test_client.py"]
        );

        let guarded = suggest(
            d,
            &[
                PathBuf::from("../escape/test_x.py"),
                PathBuf::from("-k/test_x.py"),
                PathBuf::from("examples/sub/tests/test_sub.py"),
                PathBuf::from("tests/test_deleted.py"),
            ],
        );
        assert_eq!(guarded.len(), 1);
        assert_eq!(guarded[0].argv, vec!["pytest"]);

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                d.join("tests/http/test_client.py"),
                d.join("tests/test_link.py"),
            )
            .unwrap();
            let linked = suggest(d, &[PathBuf::from("tests/test_link.py")]);
            assert_eq!(linked.len(), 1);
            assert_eq!(linked[0].argv, vec!["pytest"]);
        }
    }
}
