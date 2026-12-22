//! Read-only JS/TS test suggestions for unconfigured repositories.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

const EXTS: &str = "ts tsx mts cts js jsx mjs cjs";

use super::{coverage, Test};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    None,
    Files,
    FilesAndDirs,
}

struct Script<'a> {
    name: &'a str,
    flag: Option<&'static str>,
    focus: Focus,
}

#[cfg(test)]
pub(super) fn suggest(
    root: &Path,
    rel: &Path,
    changed: &[PathBuf],
    line: Option<u32>,
    evidence: &mut Option<coverage::Coverage>,
) -> Vec<Test> {
    let mut cache = BTreeMap::new();
    suggest_cached(root, rel, changed, line, evidence, &mut cache)
}

pub(super) fn suggest_cached(
    root: &Path,
    rel: &Path,
    changed: &[PathBuf],
    line: Option<u32>,
    evidence: &mut Option<coverage::Coverage>,
    ancestor_cache: &mut BTreeMap<PathBuf, Option<(Vec<String>, &'static str)>>,
) -> Vec<Test> {
    let manager = rel.ancestors().skip(1).find_map(|parent| {
        let member = rel.strip_prefix(parent).ok()?;
        let entry = ancestor_cache
            .entry(parent.to_path_buf())
            .or_insert_with(|| {
                let base = root.join(parent);
                let pkg = read_pkg(&base)?;
                let ws = workspaces_from_dir(&base, &pkg);
                if ws.is_empty() {
                    return None;
                }
                Some((ws, detect_pm(&base, &pkg)))
            });
        let (ws, pm) = entry.as_ref()?;
        workspace_matches(ws, member).then_some(*pm)
    });
    let dir = root.join(rel);
    let Some(pkg) = read_pkg(&dir) else {
        return Vec::new();
    };
    suggest_with_pkg(
        &dir,
        &pkg,
        changed,
        line,
        evidence,
        false,
        &BTreeSet::new(),
        manager,
    )
}

#[cfg(test)]
pub(super) fn suggest_with_options(
    dir: &Path,
    changed: &[PathBuf],
    line: Option<u32>,
    evidence: &mut Option<coverage::Coverage>,
    include_build: bool,
    skip_scripts: &BTreeSet<String>,
    workspace_manager: Option<&str>,
) -> Vec<Test> {
    let Some(pkg) = read_pkg(dir) else {
        return Vec::new();
    };
    suggest_with_pkg(
        dir,
        &pkg,
        changed,
        line,
        evidence,
        include_build,
        skip_scripts,
        workspace_manager,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn suggest_with_pkg(
    dir: &Path,
    pkg: &Value,
    changed: &[PathBuf],
    line: Option<u32>,
    evidence: &mut Option<coverage::Coverage>,
    include_build: bool,
    skip_scripts: &BTreeSet<String>,
    workspace_manager: Option<&str>,
) -> Vec<Test> {
    let pm = workspace_manager.unwrap_or_else(|| detect_pm(dir, pkg));
    let mut out: Vec<Test> = Vec::new();
    if let Some(Script { name, flag, focus }) = pick_script(pkg, skip_scripts) {
        let mut push = |targets: &[String], why: String, heuristic: bool, scope: &'static str| {
            let mut argv = vec![pm.into(), "run".into(), name.to_owned()];
            if pm == "npm" && (flag.is_some() || !targets.is_empty()) {
                argv.push("--".into());
            }
            if let Some(f) = flag {
                argv.push(f.into());
            }
            argv.extend(targets.iter().cloned());
            let mut test = Test::new(argv, &why).with_scope(scope);
            test.heuristic = heuristic;
            out.push(test);
        };
        if changed.is_empty() {
            let s = if flag.is_some() { " (one-shot)" } else { "" };
            push(&[], format!("package.json `{name}`{s}"), false, "full");
        } else if focus == Focus::None {
            push(&[], format!("project script `{name}`"), false, "full");
        } else {
            let mut edited = BTreeSet::new();
            let mut non_test = Vec::new();
            for rel in changed.iter().take(64).filter_map(|p| sanitize_rel(p)) {
                if is_test(&rel) && is_file(dir, &rel) {
                    edited.insert(rel);
                } else {
                    non_test.push(rel);
                }
            }
            *evidence = coverage::find(dir, changed, line, coverage::Format::Lcov, |path| {
                sanitize_rel(Path::new(path)).is_some() && is_test(path) && is_file(dir, path)
            });
            let covered = evidence
                .as_ref()
                .and_then(|c| c.targets(changed, &edited, 8));
            let (mut files, mut dirs) = (BTreeSet::new(), BTreeSet::new());
            if covered.is_none() || focus == Focus::FilesAndDirs {
                let want_sibling_files = covered.is_none();
                for rel in &non_test {
                    if let Some((t, is_dir)) = find_related(dir, rel, want_sibling_files) {
                        if is_dir {
                            dirs.insert(t);
                        } else {
                            files.insert(t);
                        }
                    }
                }
            }
            if let Some(targets) = covered {
                push(
                    &targets,
                    format!("tests selected using coverage/lcov.info via `{name}`"),
                    false,
                    "focused",
                );
            } else {
                let guessed = edited.is_empty();
                files.extend(edited);
                if !files.is_empty() && files.len() <= 8 {
                    let t: Vec<String> = files.into_iter().collect();
                    push(
                        &t,
                        format!("focused tests via `{name}`"),
                        guessed,
                        "focused",
                    );
                }
            }
            if focus == Focus::FilesAndDirs && !dirs.is_empty() && dirs.len() <= 4 {
                let t: Vec<String> = dirs.into_iter().collect();
                push(
                    &t,
                    format!("related package tests via `{name}`"),
                    true,
                    "focused",
                );
            }
            push(&[], format!("project script `{name}`"), false, "full");
        }
    }
    if include_build {
        if let Some(name) = pick_build_script(pkg, skip_scripts) {
            let kind = if name == "build" { "build" } else { "check" };
            out.push(
                Test::new(
                    vec![pm.into(), "run".into(), name.to_owned()],
                    &format!("package.json `{name}`"),
                )
                .with_kind(kind)
                .with_scope("full"),
            );
        }
    }
    out
}

#[cfg(test)]
pub(super) fn workspaces(dir: &Path) -> Vec<String> {
    let Some(pkg) = read_pkg(dir) else {
        return Vec::new();
    };
    workspaces_from_dir(dir, &pkg)
}

pub(super) fn workspaces_from_dir(dir: &Path, pkg: &Value) -> Vec<String> {
    let from_pkg = crate::workspace::package_json_workspaces(pkg);
    if !from_pkg.is_empty() {
        return from_pkg;
    }
    if safe_meta(dir, "pnpm-workspace.yaml").is_some_and(|m| m.is_file() && m.len() <= 64 * 1024) {
        if let Ok(text) = fs::read_to_string(dir.join("pnpm-workspace.yaml")) {
            return crate::workspace::pnpm_workspace_packages(
                &text,
                crate::workspace::PnpmList::Project,
            );
        }
    }
    Vec::new()
}

pub(super) fn workspace_matches(patterns: &[String], rel: &Path) -> bool {
    crate::workspace::workspace_member_matches(patterns, &rel.to_string_lossy().replace('\\', "/"))
}

pub(super) fn read_pkg(dir: &Path) -> Option<Value> {
    let ok = dir.is_dir()
        && safe_meta(dir, "package.json").is_some_and(|m| m.is_file() && m.len() <= 1 << 20);
    ok.then(|| fs::read_to_string(dir.join("package.json")).ok())
        .flatten()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
}

fn detect_pm(dir: &Path, pkg: &Value) -> &'static str {
    let head = pkg
        .get("packageManager")
        .and_then(Value::as_str)
        .and_then(|s| s.trim().split('@').next());
    if let Some(pm) =
        head.and_then(|h| ["pnpm", "yarn", "bun", "npm"].into_iter().find(|p| *p == h))
    {
        return pm;
    }
    [
        ("pnpm-lock.yaml", "pnpm"),
        ("yarn.lock", "yarn"),
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
        ("package-lock.json", "npm"),
        ("npm-shrinkwrap.json", "npm"),
        ("pnpm-workspace.yaml", "pnpm"),
    ]
    .into_iter()
    .find_map(|(file, pm)| is_file(dir, file).then_some(pm))
    .unwrap_or("npm")
}

fn pick_script<'a>(pkg: &'a Value, skip: &BTreeSet<String>) -> Option<Script<'a>> {
    let scripts = pkg.get("scripts")?.as_object()?;
    ["test:unit", "test-unit", "test", "unit"]
        .into_iter()
        .filter(|name| !skip.contains(*name))
        .find_map(|name| {
            let (flag, focus) = classify(scripts.get(name)?.as_str()?)?;
            Some(Script { name, flag, focus })
        })
}

fn pick_build_script<'a>(pkg: &'a Value, skip: &BTreeSet<String>) -> Option<&'a str> {
    let scripts = pkg.get("scripts")?.as_object()?;
    ["typecheck", "check", "build"]
        .into_iter()
        .filter(|name| !skip.contains(*name))
        .find(|name| {
            scripts
                .get(*name)
                .and_then(Value::as_str)
                .is_some_and(is_runnable_build)
        })
}

fn has_watch_token(tokens: &[&str]) -> bool {
    tokens.iter().any(|a| {
        matches!(
            *a,
            "watch" | "--watch" | "--watchAll" | "--watch=true" | "--watchAll=true" | "-w"
        )
    })
}

fn is_runnable_build(cmd: &str) -> bool {
    let t = cmd.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    if ["curl ", "wget ", "rm -rf", "docker "]
        .iter()
        .any(|d| lower.contains(d))
    {
        return false;
    }
    let toks: Vec<&str> = t.split_ascii_whitespace().collect();
    !has_watch_token(&toks)
}

fn classify(cmd: &str) -> Option<(Option<&'static str>, Focus)> {
    let t = cmd.trim();
    if t.is_empty() || t.to_ascii_lowercase().contains("no test specified") {
        return None;
    }
    let toks: Vec<&str> = t.split_ascii_whitespace().collect();
    // A watch-only script may reject additional flags or wait forever in CI.
    if has_watch_token(&toks) {
        return None;
    }
    if ["&&", "||", "$(", ";", "|", "`", ">", "<", "\n", "\r"]
        .iter()
        .any(|m| t.contains(m))
    {
        return Some((None, Focus::None));
    }
    let env = |x: &&str| {
        *x == "cross-env" || *x == "env" || (x.contains('=') && !x.starts_with(['-', '=']))
    };
    let i = toks.iter().position(|x| !env(x))?;
    let (bin, args) = (toks[i].rsplit('/').next().unwrap_or(""), &toks[i + 1..]);
    let has = |xs: &[&str]| args.iter().any(|a| xs.contains(a));
    match bin {
        "vitest" => {
            if matches!(
                args.first().copied(),
                Some("bench" | "typecheck" | "init" | "list")
            ) {
                return None;
            }
            let oneshot =
                args.first() == Some(&"run") || has(&["--run", "--no-watch", "--watch=false"]);
            Some(((!oneshot).then_some("--run"), Focus::FilesAndDirs))
        }
        "jest" => Some((None, Focus::FilesAndDirs)),
        "bun" if args.first() == Some(&"test") => Some((None, Focus::FilesAndDirs)),
        "node" if has(&["--test"]) => Some((None, Focus::Files)),
        _ => Some((None, Focus::None)),
    }
}

fn sanitize_rel(path: &Path) -> Option<String> {
    const SKIP: &str = "node_modules .git .anneal dist build coverage";
    let mut parts = Vec::new();
    for c in path.components() {
        match c {
            Component::CurDir => continue,
            Component::Normal(seg) => {
                let s = seg.to_str()?;
                let bad = s.is_empty()
                    || has_word(SKIP, s)
                    || s.chars().any(|ch| {
                        ch.is_control() || ch.is_whitespace() || "`$;|&<>\\'\"*?!~".contains(ch)
                    });
                if bad {
                    return None;
                }
                parts.push(s);
            }
            _ => return None,
        }
    }
    (!parts.is_empty() && !parts[0].starts_with('-')).then(|| parts.join("/"))
}

fn is_test(rel: &str) -> bool {
    let p = Path::new(rel);
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| has_word(EXTS, e))
        && p.file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.ends_with(".test") || s.ends_with(".spec"))
}

fn find_related(dir: &Path, rel: &str, want_sibling_files: bool) -> Option<(String, bool)> {
    let p = Path::new(rel);
    let (mut tdir, mut cur) = (None, p.parent());
    while let Some(anc) = cur {
        let Some(s) = anc.to_str().filter(|s| !s.is_empty()) else {
            break;
        };
        if safe_meta(dir, s).is_some_and(|m| m.is_dir()) {
            let anc_abs = dir.join(s);
            tdir = tdir.or_else(|| {
                ["__tests__", "tests", "test"].into_iter().find_map(|d| {
                    fs::symlink_metadata(anc_abs.join(d))
                        .is_ok_and(|m| m.is_dir())
                        .then(|| format!("{s}/{d}"))
                })
            });
            if fs::symlink_metadata(anc_abs.join("package.json")).is_ok_and(|m| m.is_file()) {
                return tdir
                    .or_else(|| {
                        fs::symlink_metadata(anc_abs.join("src"))
                            .is_ok_and(|m| m.is_dir())
                            .then(|| s.to_owned())
                    })
                    .map(|d| (d, true));
            }
        }
        cur = anc.parent();
    }
    if let Some(d) = tdir {
        return Some((d, true));
    }
    if !want_sibling_files {
        return None;
    }
    let (ext, stem) = (p.extension()?.to_str()?, p.file_stem()?.to_str()?);
    if !has_word(EXTS, ext) && !matches!(ext, "vue" | "svelte") {
        return None;
    }
    let par = p.parent().and_then(Path::to_str).unwrap_or("");
    let par_abs = if par.is_empty() {
        dir.to_path_buf()
    } else if safe_meta(dir, par).is_some_and(|m| m.is_dir()) {
        dir.join(par)
    } else {
        return None;
    };
    for (k, e) in [
        ("spec", ext),
        ("test", ext),
        ("spec", "ts"),
        ("test", "ts"),
        ("spec", "js"),
        ("test", "js"),
    ] {
        let name = format!("{stem}.{k}.{e}");
        if has_word(EXTS, e) && fs::symlink_metadata(par_abs.join(&name)).is_ok_and(|m| m.is_file())
        {
            let cand = if par.is_empty() {
                name
            } else {
                format!("{par}/{name}")
            };
            return Some((cand, false));
        }
    }
    None
}

fn has_word(list: &str, needle: &str) -> bool {
    list.split(' ').any(|w| w == needle)
}

fn is_file(root: &Path, rel: &str) -> bool {
    safe_meta(root, rel).is_some_and(|m| m.is_file())
}

fn safe_meta(root: &Path, rel: &str) -> Option<fs::Metadata> {
    let (mut cur, mut last) = (root.to_path_buf(), None);
    for comp in Path::new(rel).components() {
        match comp {
            Component::CurDir => continue,
            Component::Normal(seg) => {
                cur.push(seg);
                let meta = fs::symlink_metadata(&cur).ok()?;
                if meta.file_type().is_symlink() {
                    return None;
                }
                last = Some(meta);
            }
            _ => return None,
        }
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn suggest(dir: &Path, changed: &[PathBuf]) -> Vec<Test> {
        super::suggest(dir, Path::new(""), changed, None, &mut None)
    }

    fn touch(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, body).unwrap();
    }

    fn argvs(dir: &Path, changed: &[&str]) -> Vec<Vec<String>> {
        let paths: Vec<PathBuf> = changed.iter().map(PathBuf::from).collect();
        suggest(dir, &paths).into_iter().map(|t| t.argv).collect()
    }

    #[test]
    fn member_uses_owning_workspace_manager_before_adoption() {
        let tmp = tempdir().unwrap();
        touch(
            tmp.path(),
            "package.json",
            r#"{"workspaces":["packages/*"]}"#,
        );
        touch(tmp.path(), "yarn.lock", "");
        touch(
            tmp.path(),
            "packages/base/package.json",
            r#"{"scripts":{"test:unit":"node --test"}}"#,
        );
        let tests = super::suggest(tmp.path(), Path::new("packages/base"), &[], None, &mut None);
        assert_eq!(tests[0].argv, ["yarn", "run", "test:unit"]);
    }

    #[test]
    fn vue_core_scripts_overview_focused_and_related() {
        let tmp = tempdir().unwrap();
        touch(
            tmp.path(),
            "package.json",
            r#"{
                "packageManager": "pnpm@9.15.4",
                "scripts": {
                    "test": "vitest",
                    "test-unit": "vitest --project unit",
                    "test-e2e": "vitest --project e2e",
                    "test-dts": "pnpm test-dts-only",
                    "test-coverage": "vitest --project unit --coverage"
                }
            }"#,
        );
        touch(tmp.path(), "pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
        touch(
            tmp.path(),
            "packages/reactivity/package.json",
            r#"{"name":"@vue/reactivity"}"#,
        );
        touch(
            tmp.path(),
            "packages/reactivity/src/ref.ts",
            "export const r = 1;\n",
        );
        touch(tmp.path(), "packages/reactivity/__tests__/ref.spec.ts", "");

        assert_eq!(
            argvs(tmp.path(), &[]),
            vec![vec!["pnpm", "run", "test-unit", "--run"]]
        );
        assert_eq!(suggest(tmp.path(), &[]).len(), 1);

        assert_eq!(
            argvs(tmp.path(), &["packages/reactivity/__tests__/ref.spec.ts"]),
            vec![
                vec![
                    "pnpm",
                    "run",
                    "test-unit",
                    "--run",
                    "packages/reactivity/__tests__/ref.spec.ts"
                ],
                vec!["pnpm", "run", "test-unit", "--run"],
            ]
        );

        assert_eq!(
            argvs(tmp.path(), &["packages/reactivity/src/ref.ts"]),
            vec![
                vec![
                    "pnpm",
                    "run",
                    "test-unit",
                    "--run",
                    "packages/reactivity/__tests__"
                ],
                vec!["pnpm", "run", "test-unit", "--run"],
            ]
        );
    }

    #[test]
    fn test_only_vitest_sibling_and_other_package_managers() {
        let tmp = tempdir().unwrap();
        touch(
            tmp.path(),
            "package.json",
            r#"{"scripts":{"test":"vitest"}}"#,
        );
        touch(tmp.path(), "package-lock.json", "{}");
        touch(tmp.path(), "src/math.ts", "");
        touch(tmp.path(), "src/math.test.ts", "");
        assert_eq!(
            argvs(tmp.path(), &["src/math.ts"]),
            vec![
                vec!["npm", "run", "test", "--", "--run", "src/math.test.ts"],
                vec!["npm", "run", "test", "--", "--run"],
            ]
        );

        touch(tmp.path(), "src/view.spec.ts", "");
        let changed = ["src/math.ts", "src/view.spec.ts"];
        let commands = argvs(tmp.path(), &changed);
        assert_eq!(&commands[0][5..], ["src/math.test.ts", "src/view.spec.ts"]);
        touch(tmp.path(), "src/api.spec.ts", "");
        touch(
            tmp.path(),
            "coverage/lcov.info",
            "TN:src/api.spec.ts\nSF:src/math.ts\nDA:4,1\nend_of_record\n",
        );
        let commands = argvs(tmp.path(), &changed);
        assert_eq!(&commands[0][5..], ["src/api.spec.ts", "src/view.spec.ts"]);

        let y = tempdir().unwrap();
        touch(y.path(), "package.json", r#"{"scripts":{"test":"jest"}}"#);
        touch(y.path(), "yarn.lock", "");
        touch(y.path(), "src/app.spec.tsx", "");
        assert_eq!(
            argvs(y.path(), &["src/app.spec.tsx"]),
            vec![
                vec!["yarn", "run", "test", "src/app.spec.tsx"],
                vec!["yarn", "run", "test"]
            ]
        );

        let vrun = tempdir().unwrap();
        touch(
            vrun.path(),
            "package.json",
            r#"{"packageManager":"pnpm@9.0.0","scripts":{"test":"vitest run"}}"#,
        );
        assert_eq!(argvs(vrun.path(), &[]), vec![vec!["pnpm", "run", "test"]]);
    }

    #[test]
    fn rejects_unsafe_paths_placeholders_and_compound_injection() {
        let tmp = tempdir().unwrap();
        touch(
            tmp.path(),
            "package.json",
            r#"{"scripts":{"test":"vitest"}}"#,
        );
        touch(tmp.path(), "pnpm-lock.yaml", "");
        touch(tmp.path(), "-evil.spec.ts", "");
        assert_eq!(
            argvs(
                tmp.path(),
                &[
                    "-evil.spec.ts",
                    "./--config=evil.js",
                    "../escape.spec.ts",
                    "/abs/a.spec.ts",
                    "a;rm.spec.ts",
                    "node_modules/pkg/a.spec.ts",
                    "missing.spec.ts",
                ]
            ),
            vec![vec!["pnpm", "run", "test", "--run"]]
        );

        let stub = tempdir().unwrap();
        touch(
            stub.path(),
            "package.json",
            r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
        );
        assert!(argvs(stub.path(), &[]).is_empty());

        let compound = tempdir().unwrap();
        touch(
            compound.path(),
            "package.json",
            r#"{"scripts":{"test":"pnpm build && vitest run"}}"#,
        );
        touch(compound.path(), "pnpm-lock.yaml", "");
        touch(compound.path(), "src/a.spec.ts", "");
        assert_eq!(
            argvs(compound.path(), &["src/a.spec.ts"]),
            vec![vec!["pnpm", "run", "test"]]
        );
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlink_traversal() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        touch(outside.path(), "real.spec.ts", "");
        touch(
            tmp.path(),
            "package.json",
            r#"{"scripts":{"test":"vitest"}}"#,
        );
        touch(tmp.path(), "pnpm-lock.yaml", "");
        symlink(
            outside.path().join("real.spec.ts"),
            tmp.path().join("link.spec.ts"),
        )
        .unwrap();
        assert_eq!(
            argvs(tmp.path(), &["link.spec.ts"]),
            vec![vec!["pnpm", "run", "test", "--run"]]
        );

        let sym_pkg = tempdir().unwrap();
        symlink(
            tmp.path().join("package.json"),
            sym_pkg.path().join("package.json"),
        )
        .unwrap();
        assert!(argvs(sym_pkg.path(), &[]).is_empty());
    }

    #[test]
    fn partial_build_scripts_workspaces_and_skip_scripts() {
        let tmp = tempdir().unwrap();
        touch(
            tmp.path(),
            "package.json",
            r#"{
                "name": "frontend",
                "workspaces": {"packages": ["packages/*", "!packages/ignored"]},
                "scripts": {
                    "dev": "vite",
                    "build": "tsc -b && vite build",
                    "prebuild": "touch RAN"
                }
            }"#,
        );
        touch(tmp.path(), "package-lock.json", "{}");

        // Unconfigured test-only discovery stays quiet when there is no test script.
        assert!(suggest(tmp.path(), &[]).is_empty());

        let with_build = suggest_with_options(
            tmp.path(),
            &[],
            None,
            &mut None,
            true,
            &BTreeSet::new(),
            None,
        );
        assert_eq!(with_build.len(), 1);
        assert_eq!(with_build[0].argv, vec!["npm", "run", "build"]);
        assert_eq!(with_build[0].kind, Some("build"));
        assert_eq!(with_build[0].scope, Some("full"));
        assert!(!tmp.path().join("RAN").exists());

        let skip: BTreeSet<String> = ["build".to_owned()].into_iter().collect();
        assert!(
            suggest_with_options(tmp.path(), &[], None, &mut None, true, &skip, None).is_empty()
        );

        let ws = workspaces(tmp.path());
        assert!(workspace_matches(&ws, Path::new("packages/base")));
        assert!(!workspace_matches(&ws, Path::new("packages/ignored")));
        assert!(!workspace_matches(&ws, Path::new("python/ipywidgets")));

        // Watch-only build scripts are rejected.
        let watch = tempdir().unwrap();
        touch(
            watch.path(),
            "package.json",
            r#"{"scripts":{"build":"vite build --watch","typecheck":"tsc -w"}}"#,
        );
        assert!(suggest_with_options(
            watch.path(),
            &[],
            None,
            &mut None,
            true,
            &BTreeSet::new(),
            None
        )
        .is_empty());
    }
}
