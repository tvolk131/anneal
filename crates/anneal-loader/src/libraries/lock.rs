//! `anneal.libraries.lock`: the resolved, digest-pinned library graph.
//!
//! The lock is written by `anneal libraries sync|update` and read by every
//! load. It is a strict TOML subset (one `key = value` per line; values are
//! plain strings, the integer format version, or single-line string arrays),
//! parsed here without a TOML dependency and rejecting anything else, so a
//! hand-edited or hostile lock fails closed with a precise message.
//!
//! ```toml
//! version = 1
//!
//! [[root]]
//! alias = "web"
//! library = "web_rules"
//!
//! [[library]]
//! name = "web_rules"
//! version = "2.0.0"
//! source = "local"
//! path = "web_rules/2.0.0"
//! tree = "sha256:…"
//! deps = ["shell=shell_kit"]
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anneal_core::Digest;

use super::tree::{parse_sha256, render_sha256, TreeDigest};
use super::version::Version;

/// Consumer manifest file name (workspace root).
pub const MANIFEST_FILE: &str = "anneal.libraries.toml";
/// Lock file name (workspace root).
pub const LOCK_FILE: &str = "anneal.libraries.lock";

const LOCK_FORMAT: i64 = 1;
const MAX_LOCK_BYTES: u64 = 1024 * 1024;
const MAX_LIBRARIES: usize = 256;
const MAX_URL_BYTES: usize = 2048;

/// Where a locked library's bytes were obtained (only used by `sync` to
/// re-materialize; loads never read it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockedOrigin {
    /// `<name>/<version>` (directory) or `<name>/<version>.tar.gz` inside a named index source.
    Index { source: String, path: String },
    /// A pinned archive URL.
    Url { url: String },
}

/// One resolved library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedLibrary {
    pub name: String,
    pub version: Version,
    pub origin: LockedOrigin,
    /// SHA-256 of the archive the tree was read from (archives only).
    pub archive: Option<Digest>,
    /// Digest of the validated file tree; also the store directory name.
    pub tree: TreeDigest,
    /// Dependency alias (as used in `@alias//`) -> locked library name.
    pub deps: BTreeMap<String, String>,
}

/// The parsed lock.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lockfile {
    /// Workspace alias -> locked library name. Only these are visible to the workspace.
    pub roots: BTreeMap<String, String>,
    /// Library name -> locked library (one version per name).
    pub libraries: BTreeMap<String, LockedLibrary>,
}

/// `[A-Za-z_][A-Za-z0-9_]*`, at most 64 bytes: the name after `@` in `load()`.
pub fn validate_alias(alias: &str) -> Result<(), String> {
    let mut bytes = alias.bytes();
    let ok = alias.len() <= 64
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid library alias {alias:?}: use letters, digits and `_`, not starting with a digit"
        ))
    }
}

/// `[a-z0-9][a-z0-9_-]*`, at most 64 bytes.
pub fn validate_library_name(name: &str) -> Result<(), String> {
    let mut bytes = name.bytes();
    let ok = name.len() <= 64
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid library name {name:?}: use lowercase letters, digits, `_` and `-`"
        ))
    }
}

/// `[A-Za-z0-9_-]+`, at most 64 bytes.
pub fn validate_source_name(name: &str) -> Result<(), String> {
    if !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Ok(())
    } else {
        Err(format!("invalid source name {name:?}"))
    }
}

/// Accept `https://` URLs, and `http://` only for loopback hosts (local mirrors, tests).
pub fn validate_url(url: &str) -> Result<(), String> {
    let bad = |why: &str| Err(format!("invalid library URL {url:?}: {why}"));
    if url.len() > MAX_URL_BYTES
        || url
            .bytes()
            .any(|b| b.is_ascii_control() || b == b' ' || b == b'"' || b == b'\\')
    {
        return bad("too long or contains whitespace, quotes or backslashes");
    }
    if let Some(rest) = url.strip_prefix("https://") {
        if rest.is_empty() || rest.starts_with('/') {
            return bad("missing host");
        }
        return Ok(());
    }
    if let Some(rest) = url.strip_prefix("http://") {
        let host = rest.split('/').next().unwrap_or("");
        let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
        let loopback = ["127.0.0.1", "localhost", "[::1]"]
            .iter()
            .any(|h| host == *h || host.starts_with(&format!("{h}:")));
        if loopback {
            return Ok(());
        }
        return bad("plain http is allowed only for loopback hosts; use https");
    }
    bad("expected an https:// URL")
}

/// The index-relative location of `name@version`.
pub fn index_path(name: &str, version: &Version, archive: bool) -> String {
    if archive {
        format!("{name}/{version}.tar.gz")
    } else {
        format!("{name}/{version}")
    }
}

impl Lockfile {
    /// Read `<workspace_root>/anneal.libraries.lock`; `Ok(None)` when absent.
    pub fn read(workspace_root: &Path) -> Result<Option<Self>, String> {
        let path = workspace_root.join(LOCK_FILE);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("reading {LOCK_FILE}: {e}")),
        };
        if !meta.is_file() {
            return Err(format!("{LOCK_FILE} must be a regular file"));
        }
        if meta.len() > MAX_LOCK_BYTES {
            return Err(format!("{LOCK_FILE} is larger than {MAX_LOCK_BYTES} bytes"));
        }
        let text = fs::read_to_string(&path).map_err(|e| format!("reading {LOCK_FILE}: {e}"))?;
        Self::parse(&text)
            .map(Some)
            .map_err(|e| format!("{LOCK_FILE}: {e}"))
    }

    /// Parse and fully validate lock text.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut format = None;
        let mut records: Vec<(Section, usize, BTreeMap<String, Value>)> = Vec::new();
        for (idx, raw) in text.lines().enumerate() {
            let line_no = idx + 1;
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let err = |msg: String| format!("line {line_no}: {msg}");
            match line {
                "[[root]]" => {
                    records.push((Section::Root, line_no, BTreeMap::new()));
                    continue;
                }
                "[[library]]" => {
                    records.push((Section::Library, line_no, BTreeMap::new()));
                    continue;
                }
                _ if line.starts_with('[') => {
                    return Err(err(format!("unexpected section {line:?}")));
                }
                _ => {}
            }
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| err(format!("expected `key = value`, found {line:?}")))?;
            let key = key.trim();
            let value = parse_value(value.trim()).map_err(err)?;
            match records.last_mut() {
                None => {
                    if key != "version" || format.is_some() {
                        return Err(err(format!("unexpected top-level key {key:?}")));
                    }
                    match value {
                        Value::Int(n) => format = Some(n),
                        _ => return Err(err("`version` must be an integer".into())),
                    }
                }
                Some((_, _, fields)) => {
                    if fields.insert(key.to_owned(), value).is_some() {
                        return Err(err(format!("duplicate key {key:?}")));
                    }
                }
            }
        }
        match format {
            Some(LOCK_FORMAT) => {}
            Some(other) => {
                return Err(format!(
                "unsupported lock format version {other} (this Anneal reads version {LOCK_FORMAT})"
            ))
            }
            None => return Err("missing `version = 1`".into()),
        }

        let mut lock = Lockfile::default();
        for (section, line_no, mut fields) in records {
            let ctx = |msg: String| format!("entry at line {line_no}: {msg}");
            match section {
                Section::Root => {
                    let alias = take_str(&mut fields, "alias").map_err(ctx)?;
                    let library = take_str(&mut fields, "library").map_err(ctx)?;
                    no_extra(&fields).map_err(ctx)?;
                    validate_alias(&alias).map_err(ctx)?;
                    validate_library_name(&library).map_err(ctx)?;
                    if lock.roots.insert(alias.clone(), library).is_some() {
                        return Err(ctx(format!("duplicate root alias {alias:?}")));
                    }
                }
                Section::Library => {
                    let lib = parse_library(&mut fields).map_err(ctx)?;
                    no_extra(&fields).map_err(ctx)?;
                    if lock.libraries.len() >= MAX_LIBRARIES {
                        return Err(format!("more than {MAX_LIBRARIES} locked libraries"));
                    }
                    if lock.libraries.contains_key(&lib.name) {
                        return Err(ctx(format!(
                            "library {:?} is locked more than once (one version per library)",
                            lib.name
                        )));
                    }
                    lock.libraries.insert(lib.name.clone(), lib);
                }
            }
        }
        lock.validate()?;
        Ok(lock)
    }

    /// Check graph closure and acyclicity.
    pub fn validate(&self) -> Result<(), String> {
        for (alias, lib) in &self.roots {
            if !self.libraries.contains_key(lib) {
                return Err(format!(
                    "root alias {alias:?} points at {lib:?}, which is not locked"
                ));
            }
        }
        for lib in self.libraries.values() {
            for (alias, dep) in &lib.deps {
                if !self.libraries.contains_key(dep) {
                    return Err(format!(
                        "{}@{} dependency {alias:?} points at {dep:?}, which is not locked",
                        lib.name, lib.version
                    ));
                }
            }
        }
        if let Some(cycle) = self.find_cycle() {
            return Err(format!("dependency cycle: {}", cycle.join(" -> ")));
        }
        Ok(())
    }

    /// A dependency cycle as `name@version` steps, if any.
    pub fn find_cycle(&self) -> Option<Vec<String>> {
        fn visit(
            lock: &Lockfile,
            name: &str,
            stack: &mut Vec<String>,
            done: &mut BTreeSet<String>,
        ) -> Option<Vec<String>> {
            if let Some(pos) = stack.iter().position(|n| n == name) {
                let mut cycle: Vec<String> = stack[pos..].to_vec();
                cycle.push(name.to_owned());
                return Some(
                    cycle
                        .iter()
                        .map(|n| match lock.libraries.get(n) {
                            Some(l) => format!("{}@{}", l.name, l.version),
                            None => n.clone(),
                        })
                        .collect(),
                );
            }
            if done.contains(name) {
                return None;
            }
            stack.push(name.to_owned());
            if let Some(lib) = lock.libraries.get(name) {
                for dep in lib.deps.values() {
                    if let Some(c) = visit(lock, dep, stack, done) {
                        return Some(c);
                    }
                }
            }
            stack.pop();
            done.insert(name.to_owned());
            None
        }
        let mut done = BTreeSet::new();
        for name in self.libraries.keys() {
            if let Some(c) = visit(self, name, &mut Vec::new(), &mut done) {
                return Some(c);
            }
        }
        None
    }

    /// Libraries reachable from the roots, sorted by name.
    pub fn reachable(&self) -> BTreeSet<String> {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<&String> = self.roots.values().collect();
        while let Some(name) = stack.pop() {
            if seen.insert(name.clone()) {
                if let Some(lib) = self.libraries.get(name) {
                    stack.extend(lib.deps.values());
                }
            }
        }
        seen
    }

    /// Deterministic rendering (sorted roots and libraries).
    pub fn render(&self) -> String {
        let mut out = String::from(
            "# Generated by `anneal libraries sync`. Do not edit by hand.\n\
             # Loads read only this file and .anneal/libraries; they never fetch.\n\
             version = 1\n",
        );
        for (alias, lib) in &self.roots {
            out.push_str(&format!(
                "\n[[root]]\nalias = \"{alias}\"\nlibrary = \"{lib}\"\n"
            ));
        }
        for lib in self.libraries.values() {
            out.push_str(&format!(
                "\n[[library]]\nname = \"{}\"\nversion = \"{}\"\n",
                lib.name, lib.version
            ));
            match &lib.origin {
                LockedOrigin::Index { source, path } => {
                    out.push_str(&format!("source = \"{source}\"\npath = \"{path}\"\n"));
                }
                LockedOrigin::Url { url } => out.push_str(&format!("url = \"{url}\"\n")),
            }
            if let Some(archive) = &lib.archive {
                out.push_str(&format!("archive = \"{}\"\n", render_sha256(archive)));
            }
            out.push_str(&format!("tree = \"{}\"\n", lib.tree));
            let deps: Vec<String> = lib
                .deps
                .iter()
                .map(|(alias, dep)| format!("\"{alias}={dep}\""))
                .collect();
            out.push_str(&format!("deps = [{}]\n", deps.join(", ")));
        }
        out
    }
}

#[derive(Clone, Copy)]
enum Section {
    Root,
    Library,
}

enum Value {
    Str(String),
    Int(i64),
    List(Vec<String>),
}

fn parse_value(text: &str) -> Result<Value, String> {
    if let Some(inner) = text.strip_prefix('[') {
        let inner = inner
            .strip_suffix(']')
            .ok_or_else(|| format!("unterminated array {text:?}"))?
            .trim();
        let mut items = Vec::new();
        if inner.is_empty() {
            return Ok(Value::List(items));
        }
        for item in inner.split(',') {
            let item = item.trim();
            if item.is_empty() {
                continue; // trailing comma
            }
            items.push(parse_string(item)?);
        }
        return Ok(Value::List(items));
    }
    if text.starts_with('"') {
        return parse_string(text).map(Value::Str);
    }
    if !text.is_empty() && text.len() <= 9 && text.bytes().all(|b| b.is_ascii_digit()) {
        return text
            .parse()
            .map(Value::Int)
            .map_err(|_| format!("invalid integer {text:?}"));
    }
    Err(format!("unsupported value {text:?}"))
}

fn parse_string(text: &str) -> Result<String, String> {
    let inner = text
        .strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .ok_or_else(|| format!("expected a quoted string, found {text:?}"))?;
    if inner
        .chars()
        .any(|c| c == '"' || c == '\\' || c.is_control())
    {
        return Err(format!(
            "string {text:?} contains quotes, escapes or control characters"
        ));
    }
    Ok(inner.to_owned())
}

fn take_str(fields: &mut BTreeMap<String, Value>, key: &str) -> Result<String, String> {
    match fields.remove(key) {
        Some(Value::Str(s)) => Ok(s),
        Some(_) => Err(format!("`{key}` must be a string")),
        None => Err(format!("missing `{key}`")),
    }
}

fn take_opt_str(fields: &mut BTreeMap<String, Value>, key: &str) -> Result<Option<String>, String> {
    if fields.contains_key(key) {
        take_str(fields, key).map(Some)
    } else {
        Ok(None)
    }
}

fn no_extra(fields: &BTreeMap<String, Value>) -> Result<(), String> {
    match fields.keys().next() {
        Some(key) => Err(format!("unknown key {key:?}")),
        None => Ok(()),
    }
}

fn parse_library(fields: &mut BTreeMap<String, Value>) -> Result<LockedLibrary, String> {
    let name = take_str(fields, "name")?;
    validate_library_name(&name)?;
    let version = Version::parse(&take_str(fields, "version")?)?;
    let source = take_opt_str(fields, "source")?;
    let path = take_opt_str(fields, "path")?;
    let url = take_opt_str(fields, "url")?;
    let archive = take_opt_str(fields, "archive")?
        .map(|a| parse_sha256(&a))
        .transpose()?;
    let tree = TreeDigest::parse(&take_str(fields, "tree")?)?;
    let origin = match (source, path, url) {
        (Some(source), Some(path), None) => {
            validate_source_name(&source)?;
            let is_archive = path.ends_with(".tar.gz");
            if path != index_path(&name, &version, is_archive) {
                return Err(format!(
                    "path {path:?} must be {:?} or {:?}",
                    index_path(&name, &version, false),
                    index_path(&name, &version, true)
                ));
            }
            if is_archive != archive.is_some() {
                return Err("`archive` digest is required exactly for `.tar.gz` paths".into());
            }
            LockedOrigin::Index { source, path }
        }
        (None, None, Some(url)) => {
            validate_url(&url)?;
            if archive.is_none() {
                return Err("URL libraries require an `archive` digest".into());
            }
            LockedOrigin::Url { url }
        }
        _ => return Err("expected either `source` + `path` or `url`".into()),
    };
    let mut deps = BTreeMap::new();
    match fields.remove("deps") {
        Some(Value::List(items)) => {
            for item in items {
                let (alias, dep) = item
                    .split_once('=')
                    .ok_or_else(|| format!("dependency {item:?} must be `alias=library`"))?;
                validate_alias(alias)?;
                validate_library_name(dep)?;
                if deps.insert(alias.to_owned(), dep.to_owned()).is_some() {
                    return Err(format!("duplicate dependency alias {alias:?}"));
                }
            }
        }
        Some(_) => return Err("`deps` must be an array of strings".into()),
        None => return Err("missing `deps`".into()),
    }
    Ok(LockedLibrary {
        name,
        version,
        origin,
        archive,
        tree,
        deps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Lockfile {
        let tree = TreeDigest::parse(&format!("sha256:{}", "ab".repeat(32))).unwrap();
        let mut lock = Lockfile::default();
        lock.roots.insert("web".into(), "web_rules".into());
        lock.libraries.insert(
            "web_rules".into(),
            LockedLibrary {
                name: "web_rules".into(),
                version: Version::parse("2.0.0").unwrap(),
                origin: LockedOrigin::Index {
                    source: "local".into(),
                    path: "web_rules/2.0.0".into(),
                },
                archive: None,
                tree,
                deps: [("shell".to_owned(), "shell_kit".to_owned())].into(),
            },
        );
        lock.libraries.insert(
            "shell_kit".into(),
            LockedLibrary {
                name: "shell_kit".into(),
                version: Version::parse("1.1.0").unwrap(),
                origin: LockedOrigin::Url {
                    url: "https://example.invalid/shell_kit-1.1.0.tar.gz".into(),
                },
                archive: Some(Digest::of(b"archive")),
                tree,
                deps: BTreeMap::new(),
            },
        );
        lock
    }

    #[test]
    fn render_parse_round_trip_is_stable() {
        let lock = sample();
        let text = lock.render();
        let parsed = Lockfile::parse(&text).unwrap();
        assert_eq!(parsed, lock);
        assert_eq!(parsed.render(), text);
    }

    #[test]
    fn rejects_hostile_or_inconsistent_locks() {
        let good = sample().render();
        let cases = [
            good.replace("alias = \"web\"", "alias = \"../web\""),
            good.replace("path = \"web_rules/2.0.0\"", "path = \"../../etc\""),
            good.replace("name = \"shell_kit\"", "name = \"Shell/kit\""),
            good.replacen("tree = \"sha256:", "tree = \"sha256:../", 1),
            good.replace("https://example.invalid", "http://example.invalid"),
            good.replace("version = 1", "version = 2"),
            good.replace("deps = []", "deps = [\"back=web_rules\"]"),
            good.replace("library = \"web_rules\"", "library = \"missing\""),
            format!("{good}\nextra = \"x\"\n"),
            format!("{good}\n[[library]]\nname = \"web_rules\"\n"),
            good.replace("[[root]]", "[root]"),
        ];
        for (i, text) in cases.iter().enumerate() {
            assert!(Lockfile::parse(text).is_err(), "case {i} parsed:\n{text}");
        }
    }

    #[test]
    fn url_policy() {
        assert!(validate_url("https://example.com/a.tar.gz").is_ok());
        assert!(validate_url("http://127.0.0.1:8080/a.tar.gz").is_ok());
        assert!(validate_url("http://localhost/a.tar.gz").is_ok());
        assert!(validate_url("http://127.0.0.1.evil.com/a").is_err());
        assert!(validate_url("http://evil.com/a").is_err());
        assert!(validate_url("file:///etc/passwd").is_err());
        assert!(validate_url("https://a.com/x y").is_err());
    }
}
