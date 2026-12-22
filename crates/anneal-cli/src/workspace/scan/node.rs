use super::*;
use crate::workspace::{gitignore_ignores_file, package_json_workspaces, pnpm_workspace_packages};

// ---------------------------------------------------------------------------
// pnpm workspace inspection
// ---------------------------------------------------------------------------

pub(super) struct NodeCandidate {
    pub(super) rule: &'static str,
    pub(super) target_name: String,
    pub(super) scripts: BTreeMap<&'static str, &'static str>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn inspect_node_dir(
    root: &Path,
    dir: &Path,
    rel: &Path,
    build_rel: &Path,
    cargo_present: bool,
    member_of_skipped_ws: bool,
    notes: &mut Vec<String>,
    skipped_node_workspaces: &mut Vec<NodeWorkspaceBoundary>,
    cross_deps: &mut Vec<CrossPackageDep>,
) -> Option<NodeCandidate> {
    let loc = display_rel(rel);
    let pkg_path = dir.join("package.json");
    let text = match fs::read_to_string(&pkg_path) {
        Ok(t) => t,
        Err(e) => {
            notes.push(format!("skipped package.json in `{loc}`: {e}"));
            return None;
        }
    };
    let val = match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            notes.push(format!(
                "skipped package.json in `{loc}`: expected a JSON object"
            ));
            return None;
        }
        Err(e) => {
            notes.push(format!(
                "skipped package.json in `{loc}`: invalid JSON ({e})"
            ));
            return None;
        }
    };

    // Record cross-package `file:../...` dependency edges for the adoption report.
    for section in ["dependencies", "devDependencies", "optionalDependencies"] {
        if let Some(obj) = val.get(section).and_then(|v| v.as_object()) {
            for (dep_name, dep_val) in obj {
                if let Some(spec) = dep_val.as_str() {
                    if let Some(file_path) = spec.strip_prefix("file:") {
                        if path_escapes_base(Path::new(""), Path::new(file_path)) {
                            cross_deps.push(CrossPackageDep {
                                ecosystem: "node",
                                from_dir: rel.to_path_buf(),
                                to_path: file_path.to_owned(),
                                detail: format!(
                                    "`{loc}/package.json` dependency `{dep_name}` references `{spec}` outside the package directory"
                                ),
                            });
                        }
                    }
                }
            }
        }
    }

    let ws_patterns = extract_node_workspace_patterns(dir, &val);
    let mut record_skipped_ws = || {
        if !ws_patterns.is_empty() {
            skipped_node_workspaces.push(NodeWorkspaceBoundary {
                dir: rel.to_path_buf(),
                patterns: ws_patterns.clone(),
            });
        }
    };

    let rule = if is_regular_file(&dir.join("pnpm-lock.yaml")) {
        "pnpm_workspace"
    } else if is_regular_file(&dir.join("package-lock.json")) {
        if [".npmrc", "npm-shrinkwrap.json"]
            .iter()
            .any(|file| is_regular_file(&dir.join(file)))
        {
            notes.push(format!(
                "`{loc}` uses .npmrc or npm-shrinkwrap.json. Review the single-package requirements in anneal rules npm_workspace."
            ));
            record_skipped_ws();
            return None;
        }
        let locked = fs::read(dir.join("package-lock.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        let Some(lock) = locked else {
            notes.push(format!(
                "`{loc}` needs an npm v2 or v3 package-lock.json with a root package"
            ));
            record_skipped_ws();
            return None;
        };
        if let Err(reason) = validate_npm_lockfile(&lock) {
            notes.push(format!("`{loc}` {reason}"));
            record_skipped_ws();
            return None;
        }
        "npm_workspace"
    } else {
        record_skipped_ws();
        if is_regular_file(&dir.join("pnpm-workspace.yaml")) {
            let mut msg = format!(
                "`{loc}` has pnpm-workspace.yaml without pnpm-lock.yaml; run `pnpm install` to generate a lockfile before scaffolding pnpm_workspace"
            );
            if gitignore_ignores_file(root, rel, "pnpm-lock.yaml") {
                msg.push_str(
                    " (and unignore `pnpm-lock.yaml` in `.gitignore` so the lockfile stays tracked)",
                );
            }
            notes.push(msg);
        } else if is_regular_file(&dir.join("yarn.lock")) {
            notes.push(format!(
                "`{loc}` uses yarn.lock; Yarn workspaces are not auto-scaffolded yet (use `anneal plan` for native test suggestions)"
            ));
        } else if is_regular_file(&dir.join("bun.lock")) || is_regular_file(&dir.join("bun.lockb"))
        {
            notes.push(format!(
                "`{loc}` uses bun.lock; Bun workspaces are not auto-scaffolded yet (use `anneal plan` for native test suggestions)"
            ));
        } else if member_of_skipped_ws {
            // Suppress redundant unlocked-package noise for members of an enclosing JS workspace.
        } else {
            let mut ignored_locks = Vec::new();
            if gitignore_ignores_file(root, rel, "package-lock.json") {
                ignored_locks.push("`package-lock.json`");
            }
            if gitignore_ignores_file(root, rel, "pnpm-lock.yaml") {
                ignored_locks.push("`pnpm-lock.yaml`");
            }
            let gi_suffix = if ignored_locks.is_empty() {
                String::new()
            } else {
                format!(
                    "; note that `.gitignore` currently ignores {} — unignore the chosen lockfile so it stays tracked",
                    ignored_locks.join(" and ")
                )
            };
            notes.push(format!(
                "`{loc}` has package.json without a lockfile (`pnpm-lock.yaml` or `package-lock.json`); run `pnpm install` or `npm install --package-lock-only` before scaffolding (or use `anneal plan` for native test suggestions){gi_suffix}"
            ));
        }
        return None;
    };

    if rule == "npm_workspace" && val.get("workspaces").is_some() {
        notes.push(format!("`{loc}` declares npm workspace members. Review package boundaries before adopting npm_workspace."));
        record_skipped_ws();
        return None;
    }
    let target_name = node_target_name(&val, dir, rel, cargo_present);
    let mut scripts = BTreeMap::new();

    if let Some(obj) = val.get("scripts").and_then(|s| s.as_object()) {
        let get_script = |k: &str| {
            obj.get(k)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        // Prefer established check names. Add a conventional alias only
        // if there is no safe check already, so one check never runs twice.
        for key in ["check", "typecheck", "type-check", "check-types"] {
            if matches!(key, "type-check" | "check-types") && !scripts.is_empty() {
                break;
            }
            if let Some(cmd) = get_script(key) {
                match validate_node_script_safety(cmd) {
                    Ok(()) => {
                        scripts.insert(key, "build");
                    }
                    Err(reason) => {
                        notes.push(format!(
                            "`{loc}` skipped `{key}` script ({reason}); review and declare manually in `{}` if safe",
                            build_rel.display()
                        ));
                    }
                }
            }
        }
        // `test` maps directly to a test action; skip npm-init placeholders, watch-mode,
        // and dangerous commands, falling back to safe one-shot `test:unit` / `test-unit`
        // / `test:run` / `test:ci` / `test-ci`.
        let mut wired_test = false;
        if let Some(cmd) = get_script("test") {
            match validate_node_script_safety_with_scripts(cmd, obj) {
                Ok(()) => {
                    scripts.insert("test", "test");
                    wired_test = true;
                }
                Err(reason) => {
                    notes.push(format!(
                        "`{loc}` skipped `test` script ({reason}); review and declare a one-shot test script manually in `{}`",
                        build_rel.display()
                    ));
                }
            }
        }
        if !wired_test {
            for fallback in ["test:unit", "test-unit", "test:run", "test:ci", "test-ci"] {
                if let Some(cmd) = get_script(fallback) {
                    if validate_node_script_safety_with_scripts(cmd, obj).is_ok() {
                        scripts.insert(fallback, "test");
                        break;
                    }
                }
            }
        }
        if get_script("build").is_some() {
            notes.push(format!(
                "`{loc}` package.json defines a `build` script; add `\"build\": {{\"kind\": \"build\", \"output_dirs\": [\"<dir>\"]}}` in `{}` once its output directory is confirmed",
                build_rel.display()
            ));
        }
    }

    if scripts.is_empty() {
        record_skipped_ws();
        if rule == "npm_workspace" {
            notes.push(format!("`{loc}` needs a declared npm script and outputs. See anneal rules npm_workspace --examples."));
        } else {
            notes.push(format!("`{loc}` has no safe verifiable pnpm script (`check`, `typecheck`, `type-check`, `check-types`, `test`, `test:unit`, `test-unit`, `test:run`, `test:ci`, `test-ci`); declare scripts/outputs manually once confirmed (see anneal rules pnpm_workspace --examples)."));
        }
        return None;
    }
    Some(NodeCandidate {
        rule,
        target_name,
        scripts,
    })
}

fn validate_npm_lockfile(lock: &serde_json::Value) -> Result<(), String> {
    if !matches!(lock["lockfileVersion"].as_u64(), Some(2 | 3)) || !lock["packages"][""].is_object()
    {
        return Err("needs an npm v2 or v3 package-lock.json with a root package".to_owned());
    }
    let Some(packages) = lock["packages"].as_object() else {
        return Err("needs a packages table in package-lock.json".to_owned());
    };
    for (path, pkg) in packages {
        if path.is_empty() {
            if pkg.get("workspaces").is_some() {
                return Err(
                    "declares npm workspace members in package-lock.json; review package boundaries before adopting npm_workspace"
                        .to_owned(),
                );
            }
            continue;
        }
        if !path.starts_with("node_modules/")
            || path
                .split('/')
                .any(|p| matches!(p, "" | "." | "..") || p.contains('\\'))
            || pkg["link"] == true
            || pkg["inBundle"] == true
        {
            return Err(format!(
                "package-lock.json entry `{path}` uses a local link, bundled package, or unsupported path (`npm_workspace` requires HTTPS npm registry tarballs)"
            ));
        }
        let resolved_ok = pkg["resolved"]
            .as_str()
            .is_some_and(|u| u.starts_with("https://registry.npmjs.org/") && u.ends_with(".tgz"));
        if !resolved_ok {
            return Err(format!(
                "package-lock.json entry `{path}` is not an HTTPS npm registry tarball (`npm_workspace` requires https://registry.npmjs.org/*.tgz)"
            ));
        }
        let integrity_ok = pkg["integrity"]
            .as_str()
            .is_some_and(|i| i.starts_with("sha512-") && i.len() > 16);
        if !integrity_ok {
            return Err(format!(
                "package-lock.json entry `{path}` lacks SHA-512 integrity required by `npm_workspace`"
            ));
        }
    }
    Ok(())
}

fn validate_node_script_safety_with_scripts(
    cmd: &str,
    all_scripts: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), &'static str> {
    validate_node_script_safety(cmd)?;
    // Detect single-hop delegation to a watch-mode sibling script in the same
    // package.json (e.g. `"test": "nr test:unit --project=server"` where
    // `"test:unit": "vitest --project unit"`), unless the delegating segment
    // explicitly supplies a one-shot flag (`run`, `--run`, `--no-watch`, `--watch=false`).
    for segment in cmd.split("&&").flat_map(|s| s.split(';')) {
        let tokens: Vec<&str> = segment.split_ascii_whitespace().collect();
        let mut idx = 0usize;
        while let Some(tok) = tokens.get(idx) {
            if *tok == "cross-env" || *tok == "env" || (tok.contains('=') && !tok.starts_with('-'))
            {
                idx += 1;
            } else {
                break;
            }
        }
        let rest = &tokens[idx..];
        let (target_script, trailing) = match rest {
            ["nr", name, tail @ ..] => (*name, tail),
            ["npm" | "pnpm" | "yarn", "run", name, tail @ ..] if !name.starts_with('-') => {
                (*name, tail)
            }
            ["pnpm" | "yarn", name, tail @ ..]
                if !name.starts_with('-') && !matches!(*name, "exec" | "dlx" | "run") =>
            {
                (*name, tail)
            }
            _ => continue,
        };
        let caller_forces_oneshot = trailing
            .iter()
            .any(|t| matches!(*t, "run" | "--run" | "--no-watch" | "--watch=false"));
        if caller_forces_oneshot {
            continue;
        }
        if let Some(sub_cmd) = all_scripts.get(target_script).and_then(|v| v.as_str()) {
            validate_node_script_safety(sub_cmd)?;
        }
    }
    Ok(())
}

fn validate_node_script_safety(cmd: &str) -> Result<(), &'static str> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Err("empty script");
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("no test specified") {
        return Err("placeholder `no test specified` script");
    }
    let tokens: Vec<&str> = trimmed.split_ascii_whitespace().collect();
    if tokens.iter().any(|t| {
        matches!(
            *t,
            "watch" | "--watch" | "--watchAll" | "--watch=true" | "--watchAll=true" | "-w"
        )
    }) {
        return Err("watch-mode script may hang in non-interactive verification");
    }
    // Bare `vitest` (direct or via `pnpm exec` / `npx` / `npm exec` / `pnpm` / `yarn`)
    // defaults to interactive watch mode unless `run` / `--run` / `--no-watch` / `--watch=false` is passed.
    let mut cmd_tokens = tokens.as_slice();
    while let Some(first) = cmd_tokens.first() {
        if *first == "cross-env"
            || *first == "env"
            || (first.contains('=') && !first.starts_with('-'))
        {
            cmd_tokens = &cmd_tokens[1..];
        } else {
            break;
        }
    }
    let effective_bin = match cmd_tokens {
        [pm @ ("pnpm" | "npm" | "yarn"), "exec", bin, ..] if !pm.is_empty() => Some(*bin),
        ["npx" | "pnpm" | "yarn", bin, ..] if bin.rsplit('/').next() == Some("vitest") => {
            Some(*bin)
        }
        [bin, ..] => Some(*bin),
        [] => None,
    }
    .map(|t| t.rsplit('/').next().unwrap_or(t));
    if effective_bin == Some("vitest") {
        let has_oneshot = tokens
            .iter()
            .any(|t| matches!(*t, "run" | "--run" | "--no-watch" | "--watch=false"));
        if !has_oneshot {
            return Err("bare `vitest` defaults to watch mode; use `vitest run`");
        }
    }
    for danger in [
        "rm -rf",
        "curl ",
        "wget ",
        "docker ",
        "docker-compose",
        "playwright",
        "cypress",
        "npm publish",
        "pnpm publish",
        "deploy",
    ] {
        if lower.contains(danger) {
            return Err("network, browser-E2E, container, or destructive command");
        }
    }
    Ok(())
}

fn extract_node_workspace_patterns(dir: &Path, pkg: &serde_json::Value) -> Vec<String> {
    let patterns = package_json_workspaces(pkg);
    if !patterns.is_empty() || !is_regular_file(&dir.join("pnpm-workspace.yaml")) {
        return patterns;
    }
    fs::read_to_string(dir.join("pnpm-workspace.yaml"))
        .map(|text| pnpm_workspace_packages(&text, crate::workspace::PnpmList::Project))
        .unwrap_or_default()
}

fn node_target_name(
    val: &serde_json::Value,
    dir: &Path,
    rel: &Path,
    cargo_present: bool,
) -> String {
    if let Some(name) = val.get("name").and_then(|n| n.as_str()) {
        let base = sanitize_target_name(name.rsplit('/').next().unwrap_or(name));
        return if cargo_present {
            format!("{base}_web")
        } else {
            base
        };
    }
    if cargo_present {
        "web".to_owned()
    } else {
        dir_fallback_name(dir, rel, "web")
    }
}

pub(super) fn render_node_stanza(
    rule: &str,
    name: &str,
    scripts: &BTreeMap<&'static str, &'static str>,
) -> String {
    if scripts.is_empty() {
        return format!("{rule}(name = {})\n", starlark_str(name));
    }
    let mut out = format!(
        "{rule}(\n    name = {},\n    scripts = {{\n",
        starlark_str(name)
    );
    for (script_name, kind) in scripts {
        out.push_str(&format!(
            "        {}: {{\"kind\": {}}},\n",
            starlark_str(script_name),
            starlark_str(kind),
        ));
    }
    out.push_str("    },\n)\n");
    out
}
