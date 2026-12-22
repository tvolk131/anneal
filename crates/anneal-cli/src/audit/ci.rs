//! Recognize a bounded subset of literal GitHub Actions and tox shell steps.
//! A command name is evidence for review, never authorization to execute it.
//! Repo-local shell scripts invoked by CI are inspected statically with strict
//! byte and recursion bounds, never executed.
use super::{
    graph::GraphContext,
    scan::{
        display_dir, normalize_rel, read_bounded_text, safe_regular_file, WorkspaceScan,
        MAX_MANIFEST_BYTES,
    },
    Basis, Finding, Severity,
};
use std::{collections::BTreeSet, path::Path};

const MAX_LOCAL_SCRIPT_BYTES: usize = 64 * 1024;
const MAX_LOCAL_SCRIPT_DEPTH: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Check {
    Cargo(String, CargoFlags),
    Pytest { filtered: bool },
    Script(String, String),
    Make(String),
    Tool(String),
    LocalScript(String),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CargoFlags {
    all: bool,
    no_default: bool,
    names: BTreeSet<String>,
    test_targets: BTreeSet<String>,
}

impl CargoFlags {
    fn from_args(args: &[String]) -> Self {
        let mut flags = Self {
            all: false,
            no_default: false,
            names: BTreeSet::new(),
            test_targets: BTreeSet::new(),
        };
        let mut iter = args.iter().map(String::as_str).take_while(|s| *s != "--");
        while let Some(flag) = iter.next() {
            let names = match flag {
                "--all-features" => {
                    flags.all = true;
                    continue;
                }
                "--no-default-features" => {
                    flags.no_default = true;
                    continue;
                }
                "--lib" | "--bins" | "--bin" | "--tests" | "--test" | "--doc" | "--examples"
                | "--example" | "--benches" | "--bench" | "--all-targets" => {
                    flags.test_targets.insert(flag.to_owned());
                    continue;
                }
                "--features" | "-F" => iter.next(),
                _ => flag.strip_prefix("--features="),
            };
            if let Some(names) = names {
                for raw in names.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
                    let feat = raw.trim();
                    if is_safe_feature_name(feat) {
                        flags.names.insert(feat.to_owned());
                    }
                }
            }
        }
        flags
    }

    fn covers_tests(&self, d: &anneal_loader::TargetDecl) -> bool {
        // Unqualified cargo test includes both doc and integration tests.
        // A CI job that only runs --lib can legitimately opt out of both.
        let default = self.test_targets.is_empty();
        let docs = default || self.test_targets.contains("--doc");
        let integrations = default
            || self
                .test_targets
                .iter()
                .any(|s| matches!(s.as_str(), "--all-targets" | "--test" | "--tests"));
        (!docs || d.attrs.bool_opt("doctests").ok().flatten() != Some(false))
            && (!integrations
                || d.attrs
                    .string_list_opt("exclude_integration_tests")
                    .is_ok_and(|v| v.is_empty()))
    }

    fn matches(&self, d: &anneal_loader::TargetDecl) -> bool {
        self.all
            == d.attrs
                .bool_opt("all_features")
                .ok()
                .flatten()
                .unwrap_or(false)
            && self.no_default
                == d.attrs
                    .bool_opt("no_default_features")
                    .ok()
                    .flatten()
                    .unwrap_or(false)
            && d.attrs.string_list_opt("features").is_ok_and(|v| {
                v.iter()
                    .flat_map(|s| s.split(|c: char| c == ',' || c.is_ascii_whitespace()))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect::<BTreeSet<_>>()
                    == self.names
            })
    }

    fn display_suffix(&self) -> String {
        let mut parts = Vec::new();
        if self.all {
            parts.push("--all-features".to_owned());
        }
        if self.no_default {
            parts.push("--no-default-features".to_owned());
        }
        if !self.names.is_empty() {
            let joined = self.names.iter().cloned().collect::<Vec<_>>().join(",");
            parts.push(format!("--features {joined}"));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(" {}", parts.join(" "))
        }
    }
}

fn is_safe_feature_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_/+.".contains(&b))
}

fn is_safe_ident(s: &str, max_len: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_len
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b))
}

fn is_env_assignment(tok: &str) -> bool {
    tok.split_once('=').is_some_and(|(k, _)| {
        !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

fn cmd_basename(tok: &str) -> &str {
    tok.rsplit('/').next().unwrap_or(tok)
}

fn is_python_bin(tok: &str) -> bool {
    let base = cmd_basename(tok);
    matches!(base, "python" | "python3")
        || (base.starts_with("python3.") && base[8..].bytes().all(|b| b.is_ascii_digit()))
}

fn is_pytest_filtered(args: &[String]) -> bool {
    let mut skip_next = false;
    for tok in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        let s = tok.as_str();
        if matches!(s, "-k" | "-m" | "--ignore" | "--ignore-glob")
            || s.starts_with("-k=")
            || s.starts_with("-m=")
            || s.starts_with("--ignore=")
        {
            return true;
        }
        if matches!(
            s,
            "-c" | "--rootdir"
                | "--basetemp"
                | "--cov"
                | "--cov-report"
                | "--cov-config"
                | "--junitxml"
                | "-o"
                | "--tb"
                | "-n"
                | "--maxfail"
        ) {
            skip_next = true;
            continue;
        }
        if s.starts_with('-') {
            continue;
        }
        if s.contains("::") || s.ends_with(".py") {
            return true;
        }
    }
    false
}

fn is_js_verify_shorthand(script: &str) -> bool {
    if !is_safe_ident(script, 96) || script.starts_with('-') {
        return false;
    }
    if matches!(
        script,
        "install"
            | "ci"
            | "add"
            | "remove"
            | "rm"
            | "up"
            | "upgrade"
            | "init"
            | "config"
            | "cache"
            | "set"
            | "dlx"
            | "exec"
            | "link"
            | "unlink"
            | "pack"
            | "publish"
            | "login"
            | "logout"
            | "whoami"
            | "info"
            | "why"
            | "version"
            | "workspaces"
            | "workspace"
            | "node"
            | "create"
            | "patch"
            | "dedupe"
            | "dev"
            | "start"
            | "preview"
            | "serve"
            | "watch"
    ) {
        return false;
    }
    let lower = script.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "test"
            | "lint"
            | "build"
            | "check"
            | "typecheck"
            | "type-check"
            | "check-types"
            | "compile"
            | "verify"
            | "integrity"
            | "prettier"
            | "format:check"
            | "fmt"
    ) || lower.starts_with("test:")
        || lower.starts_with("test-")
        || lower.starts_with("lint:")
        || lower.starts_with("lint-")
        || lower.starts_with("build:")
        || lower.starts_with("build-")
        || lower.starts_with("check:")
        || lower.starts_with("check-")
}

/// Strip known non-executing wrapper prefixes (`ENV=val`, `uv run`, `npx`,
/// `poetry run`, `docker compose run`, `xvfb-run`, `timeout`, `arch`, `nix develop`).
fn strip_wrappers(mut words: &[String]) -> &[String] {
    for _ in 0..8 {
        while words.first().is_some_and(|s| is_env_assignment(s)) {
            words = &words[1..];
        }
        let Some(first) = words.first().map(String::as_str) else {
            break;
        };
        if first == "env" {
            let mut i = 1;
            while i < words.len() {
                if words[i] == "-u" && i + 1 < words.len() {
                    i += 2;
                } else if is_env_assignment(&words[i]) || words[i].starts_with('-') {
                    i += 1;
                } else {
                    break;
                }
            }
            words = &words[i..];
            continue;
        }
        if first == "nix" && words.get(1).map(String::as_str) == Some("develop") {
            if let Some(pos) = words.iter().position(|s| s == "--command") {
                words = &words[pos + 1..];
                continue;
            }
        }
        if first == "uv" && words.get(1).map(String::as_str) == Some("run") {
            let mut i = 2;
            while i < words.len() && words[i].starts_with('-') {
                if matches!(
                    words[i].as_str(),
                    "--extra" | "--group" | "--with" | "--python" | "-p" | "--directory"
                ) && i + 1 < words.len()
                {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            words = &words[i..];
            continue;
        }
        if matches!(first, "poetry" | "pdm" | "pipenv" | "rye" | "hatch")
            && words.get(1).map(String::as_str) == Some("run")
        {
            words = &words[2..];
            continue;
        }
        if matches!(first, "npx" | "pnpx" | "bunx") {
            let mut i = 1;
            while i < words.len()
                && matches!(
                    words[i].as_str(),
                    "-y" | "--yes" | "--no" | "--no-install" | "-q" | "--quiet"
                )
            {
                i += 1;
            }
            words = &words[i..];
            continue;
        }
        if first == "xvfb-run" {
            let mut i = 1;
            while i < words.len() && words[i].starts_with('-') {
                if matches!(words[i].as_str(), "-s" | "-n" | "-f" | "-e") && i + 1 < words.len() {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            words = &words[i..];
            continue;
        }
        if first == "timeout" && words.len() >= 3 {
            let mut i = 1;
            while i < words.len() && words[i].starts_with('-') {
                i += 1;
            }
            if i + 1 < words.len() {
                words = &words[i + 1..];
                continue;
            }
        }
        if first == "arch" && words.get(1).is_some_and(|s| s.starts_with('-')) && words.len() >= 3 {
            words = &words[2..];
            continue;
        }
        // `docker compose run [flags] <service> <cmd...>` or `docker-compose run ...`
        let dc_run_idx = if first == "docker"
            && words.get(1).map(String::as_str) == Some("compose")
            && words.get(2).map(String::as_str) == Some("run")
        {
            Some(3)
        } else if first == "docker-compose" && words.get(1).map(String::as_str) == Some("run") {
            Some(2)
        } else {
            None
        };
        if let Some(mut i) = dc_run_idx {
            while i < words.len() && words[i].starts_with('-') {
                if matches!(
                    words[i].as_str(),
                    "-e" | "-v" | "-w" | "--workdir" | "-u" | "--user" | "-p" | "--name"
                ) && i + 1 < words.len()
                {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            // Skip the service name itself.
            if i + 1 < words.len() {
                words = &words[i + 1..];
                continue;
            }
        }
        break;
    }
    words
}

fn parse_make(args: &[String]) -> Option<(Option<String>, Check)> {
    let mut subdir: Option<String> = None;
    let mut targets: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_str();
        if matches!(tok, "-v" | "--version" | "-h" | "--help") {
            return None;
        }
        if tok == "-C" || tok == "--directory" {
            if let Some(next) = args.get(i + 1) {
                subdir = Some(next.clone());
                i += 2;
                continue;
            }
        } else if let Some(rest) = tok.strip_prefix("-C") {
            if !rest.is_empty() {
                subdir = Some(rest.to_owned());
                i += 1;
                continue;
            }
        } else if let Some(rest) = tok.strip_prefix("--directory=") {
            if !rest.is_empty() {
                subdir = Some(rest.to_owned());
                i += 1;
                continue;
            }
        } else if matches!(tok, "-f" | "--file" | "--makefile" | "-I" | "-o" | "-W") {
            i += 2;
            continue;
        } else if tok.starts_with('-') || is_env_assignment(tok) {
            i += 1;
            continue;
        } else if is_safe_ident(tok, 64) {
            targets.push(tok.to_owned());
        }
        i += 1;
    }
    let meaningful: Vec<String> = targets
        .into_iter()
        .filter(|t| {
            !matches!(
                t.as_str(),
                "clean" | "distclean" | "mrproper" | "install" | "uninstall" | "help"
            )
        })
        .collect();
    if meaningful.is_empty() {
        // Explicit `make clean` or `make install` alone is housekeeping, not a check;
        // bare `make` (no targets at all) builds the default target.
        let had_non_flag = args.iter().any(|a| {
            !a.starts_with('-') && !is_env_assignment(a) && subdir.as_deref() != Some(a.as_str())
        });
        if had_non_flag {
            return None;
        }
        return Some((subdir, Check::Make("default".to_owned())));
    }
    Some((subdir, Check::Make(meaningful[0].clone())))
}

fn recognize(words: &[String]) -> Option<(Option<String>, Check)> {
    let cmd = strip_wrappers(words);
    if cmd.is_empty() {
        return None;
    }
    let first = cmd[0].as_str();
    let base = cmd_basename(first);

    // Handle `${{ env.CARGO }} <kind> ...` or `$CARGO <kind> ...`
    if cmd.len() >= 4 && cmd[0] == "${{" && cmd[1] == "env.CARGO" && cmd[2] == "}}" {
        return recognize_cargo(cmd[3].as_str(), &cmd[4..]).map(|c| (None, c));
    }
    if matches!(base, "cargo" | "$CARGO" | "${CARGO}") && cmd.len() >= 2 {
        return recognize_cargo(cmd[1].as_str(), &cmd[2..]).map(|c| (None, c));
    }

    // Handle `coverage run [flags] -m <tool> ...`
    if base == "coverage" && cmd.get(1).map(String::as_str) == Some("run") {
        let mut i = 2;
        while i < cmd.len() {
            if cmd[i] == "-m" {
                if let Some(mod_name) = cmd.get(i + 1).map(String::as_str) {
                    return recognize_python_module(mod_name, &cmd[i + 2..]).map(|c| (None, c));
                }
                break;
            }
            if cmd[i].starts_with('-') {
                i += 1;
                continue;
            }
            break;
        }
        return None;
    }

    // Handle `python[3] -m <module> ...`
    if is_python_bin(first) && cmd.get(1).map(String::as_str) == Some("-m") {
        if let Some(mod_name) = cmd.get(2).map(String::as_str) {
            return recognize_python_module(mod_name, &cmd[3..]).map(|c| (None, c));
        }
    }

    // Handle JS package managers (`npm`, `pnpm`, `yarn`, `bun`, `jlpm`)
    if matches!(base, "npm" | "pnpm" | "yarn" | "bun" | "jlpm") {
        let pm = base.to_owned();
        if let (Some(sub), Some(script)) = (
            cmd.get(1).map(String::as_str),
            cmd.get(2).map(String::as_str),
        ) {
            if matches!(sub, "run" | "run-script")
                && is_safe_ident(script, 96)
                && !matches!(script, "dev" | "start" | "preview" | "serve" | "watch")
            {
                return Some((None, Check::Script(pm, script.to_owned())));
            }
        }
        if let Some(script) = cmd.get(1).map(String::as_str) {
            let allowed = if matches!(base, "yarn" | "pnpm" | "jlpm") {
                is_js_verify_shorthand(script)
            } else {
                matches!(script, "test" | "lint" | "build" | "check" | "typecheck")
            };
            if allowed {
                return Some((None, Check::Script(pm, script.to_owned())));
            }
        }
        return None;
    }

    // Handle `make` / `gmake` / `mingw32-make`
    if matches!(base, "make" | "gmake" | "mingw32-make" | "mingw32-make.exe") {
        return parse_make(&cmd[1..]);
    }

    // Handle `cmake --build ...`, `meson test ...`, `node --test ...`, `playwright test ...`
    if base == "cmake" && cmd[1..].iter().any(|a| a == "--build") {
        return Some((None, Check::Tool("cmake --build".to_owned())));
    }
    if base == "meson" && cmd.get(1).map(String::as_str) == Some("test") {
        return Some((None, Check::Tool("meson test".to_owned())));
    }
    if base == "node" && cmd[1..].iter().any(|a| a == "--test") {
        return Some((None, Check::Tool("node --test".to_owned())));
    }
    if base == "playwright" {
        if matches!(
            cmd.get(1).map(String::as_str),
            Some("install" | "install-deps" | "merge-reports" | "show-report")
        ) {
            return None;
        }
        return Some((None, Check::Tool("playwright".to_owned())));
    }

    if base == "pytest" {
        return Some((
            None,
            Check::Pytest {
                filtered: is_pytest_filtered(&cmd[1..]),
            },
        ));
    }
    if base == "pre-commit" && cmd.get(1).map(String::as_str) == Some("run") {
        return Some((None, Check::Tool("pre-commit".to_owned())));
    }
    if matches!(
        base,
        "pyright"
            | "sphinx-build"
            | "ruff"
            | "mypy"
            | "ctest"
            | "openapi-ts"
            | "openapi-generator"
            | "vitest"
            | "jest"
            | "tsc"
            | "flake8"
            | "black"
            | "isort"
            | "pylint"
            | "bandit"
            | "eslint"
            | "prettier"
            | "biome"
            | "xo"
            | "stylelint"
            | "mocha"
            | "ava"
            | "karma"
            | "c8"
            | "nyc"
            | "cppcheck"
            | "nox"
    ) {
        return Some((None, Check::Tool(base.to_owned())));
    }
    None
}

fn recognize_cargo(kind: &str, args: &[String]) -> Option<Check> {
    if !matches!(
        kind,
        "test"
            | "check"
            | "build"
            | "doc"
            | "fmt"
            | "clippy"
            | "nextest"
            | "miri"
            | "fuzz"
            | "docs-rs"
            | "hack"
            | "deny"
            | "audit"
            | "semver-checks"
            | "llvm-cov"
            | "outdated"
    ) {
        return None;
    }
    // Skip `cargo miri setup` (setup, not a verification run).
    if kind == "miri" && args.first().map(String::as_str) == Some("setup") {
        return None;
    }
    Some(Check::Cargo(kind.to_owned(), CargoFlags::from_args(args)))
}

fn recognize_python_module(mod_name: &str, args: &[String]) -> Option<Check> {
    match mod_name {
        "pytest" => Some(Check::Pytest {
            filtered: is_pytest_filtered(args),
        }),
        "sphinx" => Some(Check::Tool("sphinx-build".to_owned())),
        "unittest"
        | "ruff"
        | "mypy"
        | "pyright"
        | "flake8"
        | "black"
        | "isort"
        | "pylint"
        | "bandit"
        | "nox"
        | "jupyterlab.browser_check" => Some(Check::Tool(mod_name.to_owned())),
        _ => None,
    }
}

impl Check {
    fn name(&self) -> String {
        match self {
            Self::Script(pm, script) => format!("{pm} run {script}"),
            Self::Tool(tool) => tool.clone(),
            Self::Pytest { filtered: false } => "pytest".to_owned(),
            Self::Pytest { filtered: true } => "pytest".to_owned(),
            Self::Make(target) => format!("make {target}"),
            Self::LocalScript(path) => path.clone(),
            Self::Cargo(kind, flags) => format!("cargo {kind}{}", flags.display_suffix()),
        }
    }

    fn covers(&self, required: &Check) -> bool {
        match (self, required) {
            (
                Self::Pytest {
                    filtered: have_filtered,
                },
                Self::Pytest {
                    filtered: want_filtered,
                },
            ) => !have_filtered || *want_filtered,
            _ => self == required,
        }
    }

    fn modeled(&self, ctx: &GraphContext, dir: &str) -> bool {
        if let Self::LocalScript(rel) = self {
            let base = cmd_basename(rel);
            return ctx.graph_mentions(None, rel) || ctx.graph_mentions(None, base);
        }
        let matches_command =
            |words: &[String]| recognize(words).is_some_and(|(_, found)| found.covers(self));
        if ctx.has_native_check_in_dir(dir, matches_command) {
            return true;
        }
        ctx.targets_in_pkg(dir)
            .iter()
            .any(|d| match (self, d.kind.as_str()) {
                (Self::Cargo(kind, flags), "cargo_workspace") => match kind.as_str() {
                    "test" => flags.matches(d) && flags.covers_tests(d),
                    "nextest" => {
                        flags.matches(d)
                            && d.attrs
                                .string_list_opt("exclude_integration_tests")
                                .is_ok_and(|v| v.is_empty())
                    }
                    "check" | "build" => flags.matches(d),
                    "fmt" => d.attrs.bool_opt("rustfmt").ok().flatten() == Some(true),
                    "clippy" => {
                        flags.matches(d) && d.attrs.bool_opt("clippy").ok().flatten() == Some(true)
                    }
                    _ => false,
                },
                (
                    Self::Pytest {
                        filtered: want_filtered,
                    },
                    "python_workspace",
                ) => d
                    .attrs
                    .string_list_opt("test")
                    .ok()
                    .and_then(|v| {
                        let mut synth = vec!["python".to_owned()];
                        synth.extend(v.iter().cloned());
                        recognize(&synth).map(|(_, c)| c)
                    })
                    .is_some_and(|have| {
                        have.covers(&Self::Pytest {
                            filtered: *want_filtered,
                        })
                    }),
                (Self::Tool(tool), "python_workspace") => d
                    .attrs
                    .string_list_opt("test")
                    .is_ok_and(|v| v.iter().any(|part| part == tool)),
                (Self::Script(pm, name), "pnpm_workspace" | "npm_workspace") => {
                    d.kind == format!("{pm}_workspace")
                        && d.attrs
                            .dict_opt("scripts")
                            .ok()
                            .flatten()
                            .is_some_and(|scripts| scripts.contains_key(name))
                }
                (_, "command_test" | "browser_test" | "genrule") => {
                    d.attrs.string_opt("cmd").ok().flatten().is_some_and(|cmd| {
                        split_shell_commands(cmd)
                            .iter()
                            .any(|s| matches_command(&tokenize_shell(s)))
                    })
                }
                _ => false,
            })
    }
}

pub(super) fn runs_pytest(d: &anneal_loader::TargetDecl) -> bool {
    match d.kind.as_str() {
        "command_test" | "browser_test" => {
            d.attrs.string_opt("cmd").ok().flatten().is_some_and(|cmd| {
                split_shell_commands(cmd).iter().any(|s| {
                    matches!(
                        recognize(&tokenize_shell(s)),
                        Some((_, Check::Pytest { .. }))
                    )
                })
            })
        }
        "python_workspace" => d
            .attrs
            .string_list_opt("test")
            .is_ok_and(|v| v.starts_with(&["-m".into(), "pytest".into()])),
        _ => false,
    }
}

/// Check structurally whether a `command_test`/`genrule`/`browser_test` shell
/// command actually invokes the given `package.json` script or its runner tool
/// (never matching an accidental substring like `test -f`).
pub(super) fn cmd_covers_js_script(cmd: &str, script: &str) -> bool {
    let lower_script = script.to_ascii_lowercase();
    for part in split_shell_commands(cmd) {
        let tokens = tokenize_shell(&part);
        let Some((_, check)) = recognize(&tokens) else {
            continue;
        };
        match check {
            Check::Script(_, ref s) if s == script => return true,
            Check::Tool(ref tool) => match lower_script.as_str() {
                "test" | "test:unit" | "test-unit" | "test:ci" | "unit"
                    if matches!(
                        tool.as_str(),
                        "vitest" | "jest" | "mocha" | "ava" | "karma" | "node --test"
                    ) =>
                {
                    return true;
                }
                "test:e2e" | "e2e" if tool == "playwright" => return true,
                "typecheck" | "type-check" | "tsc" if tool == "tsc" => return true,
                "lint" | "check"
                    if matches!(
                        tool.as_str(),
                        "eslint" | "biome" | "xo" | "prettier" | "stylelint"
                    ) =>
                {
                    return true;
                }
                _ => {}
            },
            _ => {}
        }
    }
    false
}

/// Split a shell command string on `;`, `&&`, `||`, `|`, and `\n` outside quotes,
/// stripping `#` comments outside quotes.
fn split_shell_commands(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut chars = input.chars().peekable();
    let mut quote: Option<char> = None;

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == '\\' && q == '"' {
                    cur.push(ch);
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else {
                    if ch == q {
                        quote = None;
                    }
                    cur.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    cur.push(ch);
                }
                '#' if cur.is_empty() || cur.ends_with(char::is_whitespace) => {
                    // Comment runs until newline.
                    for c in chars.by_ref() {
                        if c == '\n' {
                            break;
                        }
                    }
                    let trimmed = cur.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_owned());
                    }
                    cur.clear();
                }
                ';' | '&' | '|' | '\n' => {
                    let trimmed = cur.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_owned());
                    }
                    cur.clear();
                }
                _ => cur.push(ch),
            },
        }
    }
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_owned());
    }
    parts
}

/// Quote-aware shell word tokenizer (stops before output redirections like `>`).
fn tokenize_shell(part: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = part.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == '\\' && q == '"' {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else if ch == q {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                '>' | '<' => {
                    if in_token {
                        tokens.push(std::mem::take(&mut cur));
                    }
                    break;
                }
                c if c.is_ascii_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                _ => {
                    cur.push(ch);
                    in_token = true;
                }
            },
        }
    }
    if in_token {
        tokens.push(cur);
    }
    tokens
}

fn clean(s: &str) -> &str {
    s.trim().trim_matches(['\'', '"'])
}

/// Resolve `cd <dest>` relative to `cur`, handling `.` and `..` safely without
/// escaping above workspace root.
fn resolve_cd(cur: &str, dest: &str) -> Option<String> {
    if dest.is_empty()
        || dest.starts_with('/')
        || dest.starts_with('~')
        || dest.contains('$')
        || dest.contains('\0')
    {
        return None;
    }
    let mut stack: Vec<String> = if cur.is_empty() {
        Vec::new()
    } else if cur == "<dynamic>" {
        return None;
    } else {
        cur.split('/').map(str::to_owned).collect()
    };
    for comp in dest.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            seg => stack.push(seg.to_owned()),
        }
    }
    Some(stack.join("/"))
}

fn is_verify_like_local_script(rel: &str) -> bool {
    let base = cmd_basename(rel).to_ascii_lowercase();
    if base.contains("install")
        || base.contains("setup")
        || base.contains("deploy")
        || base.contains("publish")
        || base.contains("release")
        || base.contains("prestart")
        || base.contains("pre_start")
    {
        return false;
    }
    base.contains("test")
        || base.contains("lint")
        || base.contains("check")
        || base.contains("verify")
        || base.contains("format")
        || base.contains("fmt")
        || base.contains("gen")
        || base.contains("build")
        || base.contains("validate")
}

/// Extract a repo-local script path if `tokens` invokes `bash <path>`, `sh <path>`,
/// `python[3] <path>`, or `./<path>` / `<dir>/<script>`.
fn local_script_invocation(root: &Path, dir: &str, tokens: &[String]) -> Option<(String, bool)> {
    let cmd = strip_wrappers(tokens);
    let first = cmd.first()?.as_str();
    let base = cmd_basename(first);
    let (candidate, is_shell) = if matches!(base, "bash" | "sh" | "zsh") {
        let mut idx = 1;
        while idx < cmd.len() && cmd[idx].starts_with('-') {
            if cmd[idx] == "-c" {
                return None;
            }
            idx += 1;
        }
        (cmd.get(idx)?.as_str(), true)
    } else if is_python_bin(first) {
        let arg = cmd.get(1)?.as_str();
        if arg.starts_with('-') {
            return None;
        }
        (arg, false)
    } else if first.contains('/') && !first.starts_with('/') && !first.contains('$') {
        (first, true)
    } else {
        return None;
    };

    if candidate.starts_with('/') || candidate.contains('$') || candidate.contains('\0') {
        return None;
    }
    let resolved = resolve_cd(dir, candidate)?;
    if resolved.is_empty() {
        return None;
    }
    safe_regular_file(root, &resolved)?;
    Some((resolved, is_shell))
}

#[allow(clippy::too_many_arguments)]
fn inspect_command_tokens(
    root: &Path,
    ctx: &GraphContext,
    dir: &mut String,
    tokens: &[String],
    line_no: usize,
    gaps: &mut BTreeSet<String>,
    depth: usize,
    visited: &mut BTreeSet<String>,
) -> bool {
    if tokens.is_empty() {
        return false;
    }
    if tokens.len() == 2 && tokens[0] == "cd" {
        *dir = resolve_cd(dir, &tokens[1]).unwrap_or_else(|| "<dynamic>".into());
        return false;
    }
    if let Some((subdir, check)) = recognize(tokens) {
        let manifest_dir = tokens
            .windows(2)
            .find(|pair| pair[0] == "--manifest-path")
            .and_then(|pair| pair[1].strip_suffix("/Cargo.toml"))
            .map(|sub| resolve_cd(dir, sub).unwrap_or_else(|| "<dynamic>".into()));
        let make_dir = subdir
            .as_deref()
            .map(|sub| resolve_cd(dir, sub).unwrap_or_else(|| "<dynamic>".into()));
        let effective_dir = manifest_dir
            .as_deref()
            .or(make_dir.as_deref())
            .unwrap_or(dir.as_str());
        if !check.modeled(ctx, effective_dir) {
            gaps.insert(format!(
                "line {} in {} · {}",
                line_no,
                display_dir(effective_dir),
                check.name()
            ));
        }
        return true;
    }

    // Statically inspect repo-local shell/python scripts invoked by CI (bounded, no execution).
    if depth < MAX_LOCAL_SCRIPT_DEPTH {
        if let Some((script_rel, is_shell)) = local_script_invocation(root, dir, tokens) {
            if is_shell && visited.insert(script_rel.clone()) {
                if let Some(text) = read_bounded_text(root, &script_rel, MAX_LOCAL_SCRIPT_BYTES) {
                    let mut script_dir = dir.clone();
                    let mut found_any = false;
                    let logical_lines = join_shell_continuations(&text);
                    for logical in logical_lines {
                        for part in split_shell_commands(&logical) {
                            let sub_tokens = tokenize_shell(&part);
                            if inspect_command_tokens(
                                root,
                                ctx,
                                &mut script_dir,
                                &sub_tokens,
                                line_no,
                                gaps,
                                depth + 1,
                                visited,
                            ) {
                                found_any = true;
                            }
                        }
                    }
                    if found_any {
                        return true;
                    }
                }
            }
            if is_verify_like_local_script(&script_rel) {
                let check = Check::LocalScript(script_rel);
                if !check.modeled(ctx, dir) {
                    gaps.insert(format!(
                        "line {} in {} · {}",
                        line_no,
                        display_dir(dir),
                        check.name()
                    ));
                }
                return true;
            }
        }
    }
    false
}

fn join_shell_continuations(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for raw in text.lines() {
        let trimmed = raw.trim();
        if cur.is_empty() && (trimmed.is_empty() || trimmed.starts_with('#')) {
            continue;
        }
        if let Some(prefix) = trimmed.strip_suffix('\\') {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(prefix.trim_end());
        } else {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(trimmed);
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScalarMode {
    None,
    Literal,
    Folded,
}

fn extract_step_commands(
    step: &[&str],
    step_indent: usize,
    base_line: usize,
) -> Vec<(usize, String)> {
    let mut commands = Vec::new();
    let mut mode = ScalarMode::None;
    let mut body_indent: Option<usize> = None;
    let mut pending: Option<(usize, String)> = None;

    let flush = |pending: &mut Option<(usize, String)>, commands: &mut Vec<(usize, String)>| {
        if let Some((ln, buf)) = pending.take() {
            let trimmed = buf.trim();
            if !trimmed.is_empty() {
                commands.push((ln, trimmed.to_owned()));
            }
        }
    };

    for (offset, line) in step.iter().enumerate() {
        let line_no = base_line + offset;
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();

        if let Some(run_val) = trimmed.trim_start_matches("- ").strip_prefix("run:") {
            flush(&mut pending, &mut commands);
            let val = run_val.trim();
            body_indent = None;
            if val.starts_with('|') {
                mode = ScalarMode::Literal;
            } else if val.starts_with('>') {
                mode = ScalarMode::Folded;
            } else {
                mode = ScalarMode::None;
                let cleaned = clean(val);
                if !cleaned.is_empty() && !cleaned.starts_with('#') {
                    commands.push((line_no, cleaned.to_owned()));
                }
            }
            continue;
        }

        if mode == ScalarMode::None {
            continue;
        }

        if trimmed.is_empty() {
            if mode == ScalarMode::Folded {
                flush(&mut pending, &mut commands);
            }
            continue;
        }

        let min_indent = body_indent.unwrap_or(step_indent + 3);
        if indent < min_indent {
            flush(&mut pending, &mut commands);
            mode = ScalarMode::None;
            body_indent = None;
            continue;
        }
        if body_indent.is_none() {
            body_indent = Some(indent);
        }

        if trimmed.starts_with('#') && pending.is_none() {
            continue;
        }

        match mode {
            ScalarMode::Literal => {
                if let Some(prefix) = trimmed.strip_suffix('\\') {
                    match &mut pending {
                        Some((_, buf)) => {
                            buf.push(' ');
                            buf.push_str(prefix.trim_end());
                        }
                        None => {
                            pending = Some((line_no, prefix.trim_end().to_owned()));
                        }
                    }
                } else if let Some((ln, mut buf)) = pending.take() {
                    buf.push(' ');
                    buf.push_str(trimmed);
                    commands.push((ln, buf));
                } else {
                    commands.push((line_no, trimmed.to_owned()));
                }
            }
            ScalarMode::Folded => {
                let text = trimmed.strip_suffix('\\').unwrap_or(trimmed).trim_end();
                match &mut pending {
                    Some((_, buf)) => {
                        buf.push(' ');
                        buf.push_str(text);
                    }
                    None => {
                        pending = Some((line_no, text.to_owned()));
                    }
                }
            }
            ScalarMode::None => {}
        }
    }
    flush(&mut pending, &mut commands);
    commands
}

/// Extract workflow-level and per-line job-level `defaults.run.working-directory`
/// from a GitHub Actions workflow YAML without executing anything.
fn workflow_default_cwds(lines: &[&str]) -> Vec<Option<String>> {
    let mut per_line = vec![None; lines.len()];
    let mut workflow_default: Option<String> = None;
    let mut job_default: Option<String> = None;
    let mut in_jobs = false;
    let mut job_indent: Option<usize> = None;
    let mut in_defaults_at: Option<(usize, bool)> = None; // (indent, is_job)
    let mut in_defaults_run_at: Option<(usize, bool)> = None;

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            per_line[idx] = job_default.clone().or_else(|| workflow_default.clone());
            continue;
        }
        let indent = line.len() - trimmed.len();

        if indent == 0 {
            in_defaults_at = None;
            in_defaults_run_at = None;
            if trimmed == "jobs:" {
                in_jobs = true;
                job_indent = None;
                job_default = None;
            } else {
                in_jobs = false;
                job_indent = None;
                job_default = None;
                if trimmed == "defaults:" {
                    in_defaults_at = Some((0, false));
                }
            }
        } else if in_jobs {
            if job_indent.is_none() && trimmed.ends_with(':') && !trimmed.starts_with("- ") {
                job_indent = Some(indent);
                job_default = None;
                in_defaults_at = None;
                in_defaults_run_at = None;
            } else if job_indent == Some(indent)
                && trimmed.ends_with(':')
                && !trimmed.starts_with("- ")
            {
                job_default = None;
                in_defaults_at = None;
                in_defaults_run_at = None;
            }
        }

        if let Some((d_indent, _)) = in_defaults_at {
            if indent <= d_indent && trimmed != "defaults:" {
                in_defaults_at = None;
                in_defaults_run_at = None;
            }
        }
        if let Some((r_indent, _)) = in_defaults_run_at {
            if indent <= r_indent && trimmed != "run:" {
                in_defaults_run_at = None;
            }
        }

        if in_jobs && trimmed == "defaults:" && job_indent.is_some_and(|ji| indent > ji) {
            in_defaults_at = Some((indent, true));
            in_defaults_run_at = None;
        } else if let Some((d_indent, is_job)) = in_defaults_at {
            if indent > d_indent && trimmed == "run:" {
                in_defaults_run_at = Some((indent, is_job));
            }
        }
        if let Some((r_indent, is_job)) = in_defaults_run_at {
            if indent > r_indent {
                if let Some(raw_wd) = trimmed.strip_prefix("working-directory:") {
                    let wd = clean(raw_wd).to_owned();
                    if is_job {
                        job_default = Some(wd);
                    } else {
                        workflow_default = Some(wd);
                    }
                }
            }
        }
        per_line[idx] = job_default.clone().or_else(|| workflow_default.clone());
    }
    per_line
}

pub(super) fn audit(
    root: &Path,
    ctx: &GraphContext,
    scan: &WorkspaceScan,
    heuristics: &mut Vec<Finding>,
) {
    for path in scan.ci_workflows.iter().chain(&scan.tox_configs) {
        let Some(text) = read_bounded_text(root, path, MAX_MANIFEST_BYTES) else {
            heuristics.push(Finding {
                code: "ci_workflow_gap",
                basis: Basis::Heuristic,
                severity: Severity::Medium,
                subject: path.clone(),
                summary: "Workflow exceeded the read limit or could not be inspected".into(),
                evidence: vec![],
                suggestion: "Review verification steps in this workflow manually.".into(),
            });
            continue;
        };
        if path.ends_with("tox.ini") {
            let dir = Path::new(path)
                .parent()
                .and_then(Path::to_str)
                .unwrap_or_default();
            let mut in_env = false;
            let mut commands = false;
            let mut steps = BTreeSet::new();
            for (i, line) in text.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with('[') {
                    in_env = trimmed == "[testenv]" || trimmed.starts_with("[testenv:");
                    commands = false;
                } else if in_env && !trimmed.starts_with(['#', ';']) && !trimmed.is_empty() {
                    let cmd = if commands && line.starts_with(char::is_whitespace) {
                        trimmed
                    } else {
                        commands = false;
                        let Some((key, value)) = trimmed.split_once('=') else {
                            continue;
                        };
                        if key.trim() != "commands" {
                            continue;
                        }
                        commands = true;
                        value.trim()
                    };
                    let tokens = tokenize_shell(cmd);
                    if let Some((_, check)) = recognize(&tokens) {
                        if !check.modeled(ctx, dir) {
                            steps.insert(format!(
                                "line {} in {} · {}",
                                i + 1,
                                display_dir(dir),
                                check.name()
                            ));
                        }
                    }
                }
            }
            report_gaps(path, steps, heuristics);
            continue;
        }
        let mut gaps = BTreeSet::new();
        // Use step boundaries rather than matching every word in the YAML
        // (for example, names, environment variables or commented commands).
        let lines: Vec<_> = text.lines().collect();
        let default_cwds = workflow_default_cwds(&lines);
        let mut start = 0;
        while start < lines.len() {
            let first = lines[start];
            let trimmed = first.trim_start();
            if !trimmed.starts_with("- ") {
                start += 1;
                continue;
            }
            let indent = first.len() - trimmed.len();
            let end = (start + 1..lines.len())
                .find(|i| {
                    let t = lines[*i].trim_start();
                    !t.is_empty() && lines[*i].len() - t.len() <= indent
                })
                .unwrap_or(lines.len());
            let step = &lines[start..end];
            let step_cwd = step
                .iter()
                .find_map(|s| {
                    s.trim()
                        .trim_start_matches("- ")
                        .strip_prefix("working-directory:")
                })
                .map(clean);
            let effective_cwd = step_cwd
                .or_else(|| default_cwds[start].as_deref())
                .unwrap_or(".");
            let mut dir = if effective_cwd == "." {
                String::new()
            } else {
                normalize_rel(effective_cwd).unwrap_or_else(|| "<dynamic>".into())
            };
            let step_commands = extract_step_commands(step, indent, start + 1);
            for (line_no, command) in step_commands {
                for part in split_shell_commands(&command) {
                    let tokens = tokenize_shell(&part);
                    let mut visited = BTreeSet::new();
                    inspect_command_tokens(
                        root,
                        ctx,
                        &mut dir,
                        &tokens,
                        line_no,
                        &mut gaps,
                        0,
                        &mut visited,
                    );
                }
            }
            start = end;
        }
        report_gaps(path, gaps, heuristics);
    }
}

fn report_gaps(path: &str, gaps: BTreeSet<String>, heuristics: &mut Vec<Finding>) {
    if !gaps.is_empty() {
        heuristics.push(Finding {
            code: "ci_workflow_gap",
            basis: Basis::Heuristic,
            severity: Severity::Medium,
            subject: path.to_owned(),
            summary: format!(
                "{} workflow step(s) have no matching command in the same package",
                gaps.len()
            ),
            evidence: gaps.into_iter().take(32).collect(),
            suggestion: "Compare runner arguments, inputs and test scope. Declare missing checks in BUILD or document infrastructure that only CI provides.".into(),
        });
    }
}
