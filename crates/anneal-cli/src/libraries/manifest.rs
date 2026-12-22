//! `anneal.libraries.toml` (workspace) and `anneal-library.toml` (library) parsing.
//!
//! Both are parsed strictly: unknown keys are errors, names are validated
//! with the same rules the lock uses, and every requirement must parse.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anneal_core::Digest;
use anneal_loader::libraries::{
    parse_sha256, validate_alias, validate_library_name, validate_source_name, validate_url,
    Requirement, Version, VersionReq, MANIFEST_FILE,
};
use toml::{Table, Value};

/// A named directory index of library releases.
#[derive(Debug, Clone)]
pub struct IndexSource {
    /// As written in the manifest (for messages).
    pub display: String,
    /// Absolute (workspace-relative paths are joined to the root).
    pub path: PathBuf,
}

/// Where a workspace dependency comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecOrigin {
    /// Any configured index, or the named one.
    Index(Option<String>),
    /// One pinned archive.
    Url { url: String, sha256: Digest },
}

/// One `[libraries]` entry.
#[derive(Debug, Clone)]
pub struct RootSpec {
    pub library: String,
    pub req: VersionReq,
    pub origin: SpecOrigin,
}

/// The parsed workspace manifest.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceManifest {
    pub sources: BTreeMap<String, IndexSource>,
    /// Alias -> spec.
    pub libraries: BTreeMap<String, RootSpec>,
}

/// A library's own manifest.
#[derive(Debug, Clone)]
pub struct LibraryManifest {
    pub name: String,
    pub version: Version,
    /// Alias -> requirement.
    pub deps: BTreeMap<String, Requirement>,
}

pub const EXAMPLE: &str = r#"[sources]
local = { path = "third_party/library-index" }

[libraries]
web = { library = "web_rules", version = "^2.0" }
"#;

impl WorkspaceManifest {
    /// Read `<root>/anneal.libraries.toml`; `Ok(None)` when absent.
    pub fn read(root: &Path) -> Result<Option<Self>, String> {
        let path = root.join(MANIFEST_FILE);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Err(format!("{MANIFEST_FILE} must be a regular file")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("reading {MANIFEST_FILE}: {e}")),
        }
        let text =
            fs::read_to_string(&path).map_err(|e| format!("reading {MANIFEST_FILE}: {e}"))?;
        Self::parse(root, &text)
            .map(Some)
            .map_err(|e| format!("{MANIFEST_FILE}: {e}"))
    }

    pub fn parse(root: &Path, text: &str) -> Result<Self, String> {
        let mut table: Table = text.parse().map_err(|e| format!("{e}"))?;
        let mut manifest = WorkspaceManifest::default();
        if let Some(sources) = take_table(&mut table, "sources")? {
            for (name, value) in sources {
                validate_source_name(&name)?;
                let mut spec = as_table(value, &format!("sources.{name}"))?;
                let path = take_string(&mut spec, "path")?
                    .ok_or_else(|| format!("sources.{name}: missing `path`"))?;
                no_extra(&spec, &format!("sources.{name}"))?;
                if path.is_empty() || path.contains('\0') {
                    return Err(format!("sources.{name}: invalid path"));
                }
                manifest.sources.insert(
                    name,
                    IndexSource {
                        path: root.join(&path),
                        display: path,
                    },
                );
            }
        }
        if let Some(libraries) = take_table(&mut table, "libraries")? {
            for (alias, value) in libraries {
                validate_alias(&alias)?;
                let ctx = format!("libraries.{alias}");
                let spec = match value {
                    Value::String(req) => RootSpec {
                        library: alias.clone(),
                        req: VersionReq::parse(&req).map_err(|e| format!("{ctx}: {e}"))?,
                        origin: SpecOrigin::Index(None),
                    },
                    other => {
                        let mut t = as_table(other, &ctx)?;
                        let library =
                            take_string(&mut t, "library")?.unwrap_or_else(|| alias.clone());
                        let version = take_string(&mut t, "version")?;
                        let source = take_string(&mut t, "source")?;
                        let url = take_string(&mut t, "url")?;
                        let sha256 = take_string(&mut t, "sha256")?;
                        no_extra(&t, &ctx)?;
                        validate_library_name(&library).map_err(|e| format!("{ctx}: {e}"))?;
                        let req = match &version {
                            Some(v) => VersionReq::parse(v).map_err(|e| format!("{ctx}: {e}"))?,
                            None if url.is_some() => VersionReq::parse("*").expect("valid"),
                            None => return Err(format!("{ctx}: missing `version`")),
                        };
                        let origin = match (source, url, sha256) {
                            (source, None, None) => {
                                if let Some(source) = &source {
                                    if !manifest.sources.contains_key(source) {
                                        return Err(format!(
                                            "{ctx}: unknown source {source:?} (declare it under [sources])"
                                        ));
                                    }
                                }
                                SpecOrigin::Index(source)
                            }
                            (None, Some(url), Some(sha)) => {
                                validate_url(&url).map_err(|e| format!("{ctx}: {e}"))?;
                                let sha256 =
                                    parse_sha256(&sha).map_err(|e| format!("{ctx}: {e}"))?;
                                SpecOrigin::Url { url, sha256 }
                            }
                            (None, Some(_), None) => {
                                return Err(format!(
                                "{ctx}: `url` requires `sha256 = \"sha256:<hex>\"` of the archive \
                                     (print it with `anneal libraries pack`)"
                            ))
                            }
                            _ => {
                                return Err(format!(
                                    "{ctx}: use either `source` or `url` + `sha256`, not both"
                                ))
                            }
                        };
                        RootSpec {
                            library,
                            req,
                            origin,
                        }
                    }
                };
                manifest.libraries.insert(alias, spec);
            }
        }
        no_extra(&table, "top level")?;
        // Two aliases for one library must agree on where it comes from.
        let mut origins: BTreeMap<&str, &SpecOrigin> = BTreeMap::new();
        for (alias, spec) in &manifest.libraries {
            if let Some(prev) = origins.insert(&spec.library, &spec.origin) {
                if prev != &spec.origin {
                    return Err(format!(
                        "libraries.{alias}: library `{}` is declared more than once with different sources",
                        spec.library
                    ));
                }
            }
        }
        Ok(manifest)
    }
}

impl LibraryManifest {
    pub fn parse(text: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(text).map_err(|_| "manifest is not UTF-8".to_owned())?;
        let mut table: Table = text.parse().map_err(|e| format!("{e}"))?;
        let mut library = take_table(&mut table, "library")?.ok_or("missing [library] table")?;
        let name = take_string(&mut library, "name")?.ok_or("missing library.name")?;
        validate_library_name(&name)?;
        let version = Version::parse(
            &take_string(&mut library, "version")?.ok_or("missing library.version")?,
        )?;
        // Optional free text for humans; validated as a string, not used.
        take_string(&mut library, "description")?;
        no_extra(&library, "[library]")?;
        let mut deps = BTreeMap::new();
        if let Some(table) = take_table(&mut table, "dependencies")? {
            for (alias, value) in table {
                validate_alias(&alias)?;
                let ctx = format!("dependencies.{alias}");
                let (library, req) = match value {
                    Value::String(req) => (alias.clone(), req),
                    other => {
                        let mut t = as_table(other, &ctx)?;
                        let library =
                            take_string(&mut t, "library")?.unwrap_or_else(|| alias.clone());
                        let req = take_string(&mut t, "version")?
                            .ok_or_else(|| format!("{ctx}: missing `version`"))?;
                        // Sources are the consumer's choice, never a library's.
                        no_extra(
                            &t,
                            &format!("{ctx} (libraries may not choose sources or URLs)"),
                        )?;
                        (library, req)
                    }
                };
                validate_library_name(&library).map_err(|e| format!("{ctx}: {e}"))?;
                if library == name {
                    return Err(format!("{ctx}: a library cannot depend on itself"));
                }
                let req = VersionReq::parse(&req).map_err(|e| format!("{ctx}: {e}"))?;
                deps.insert(alias, Requirement { library, req });
            }
        }
        no_extra(&table, "top level")?;
        Ok(LibraryManifest {
            name,
            version,
            deps,
        })
    }
}

fn take_table(table: &mut Table, key: &str) -> Result<Option<Table>, String> {
    match table.remove(key) {
        None => Ok(None),
        Some(Value::Table(t)) => Ok(Some(t)),
        Some(_) => Err(format!("`{key}` must be a table")),
    }
}

fn as_table(value: Value, ctx: &str) -> Result<Table, String> {
    match value {
        Value::Table(t) => Ok(t),
        _ => Err(format!("{ctx} must be a table or a version string")),
    }
}

fn take_string(table: &mut Table, key: &str) -> Result<Option<String>, String> {
    match table.remove(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn no_extra(table: &Table, ctx: &str) -> Result<(), String> {
    match table.keys().next() {
        Some(key) => Err(format!("{ctx}: unknown key {key:?}")),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(text: &str) -> Result<WorkspaceManifest, String> {
        WorkspaceManifest::parse(Path::new("/ws"), text)
    }

    #[test]
    fn workspace_manifest_forms() {
        let m = ws(r#"
[sources]
local = { path = "index" }

[libraries]
shell_kit = "^1.0"
web = { library = "web_rules", version = "~2.0", source = "local" }
pinned = { url = "https://example.com/p.tar.gz", sha256 = "sha256:0000000000000000000000000000000000000000000000000000000000000000" }
"#)
        .unwrap();
        assert_eq!(m.sources["local"].path, Path::new("/ws/index"));
        assert_eq!(m.libraries["shell_kit"].library, "shell_kit");
        assert_eq!(m.libraries["web"].library, "web_rules");
        assert_eq!(
            m.libraries["web"].origin,
            SpecOrigin::Index(Some("local".into()))
        );
        assert!(matches!(
            m.libraries["pinned"].origin,
            SpecOrigin::Url { .. }
        ));
        assert!(m.libraries["pinned"]
            .req
            .matches(&Version::parse("9.9.9").unwrap()));
        ws(EXAMPLE).unwrap();
    }

    #[test]
    fn workspace_manifest_rejections() {
        for (text, needle) in [
            ("[libraries]\nx = { version = \"1\", typo = 1 }\n", "unknown key \"typo\""),
            ("[libraries]\nx = { version = \"1\", source = \"nope\" }\n", "unknown source"),
            ("[libraries]\nx = { url = \"https://e.com/x.tar.gz\" }\n", "requires `sha256"),
            (
                "[libraries]\nx = { url = \"http://e.com/x.tar.gz\", sha256 = \"sha256:00\" }\n",
                "https",
            ),
            ("[libraries]\nx = { library = \"x\" }\n", "missing `version`"),
            ("[libraries]\nx = \"not a version\"\n", "libraries.x"),
            ("[libraries]\n\"../x\" = \"1\"\n", "alias"),
            ("[unknown]\n", "unknown key"),
            (
                "[sources]\na = { path = \"a\" }\nb = { path = \"b\" }\n[libraries]\nx = { version = \"1\", source = \"a\" }\ny = { library = \"x\", version = \"1\", source = \"b\" }\n",
                "different sources",
            ),
        ] {
            let err = ws(text).expect_err(text);
            assert!(err.contains(needle), "{text}: {err}");
        }
    }

    #[test]
    fn library_manifests_cannot_choose_origins() {
        let ok = LibraryManifest::parse(
            b"[library]\nname = \"web_rules\"\nversion = \"2.1.0\"\ndescription = \"x\"\n\n[dependencies]\nshell = { library = \"shell_kit\", version = \"^1.1\" }\nbase = \"1\"\n",
        )
        .unwrap();
        assert_eq!(ok.deps["shell"].library, "shell_kit");
        assert_eq!(ok.deps["base"].library, "base");
        for (text, needle) in [
            ("[library]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\nb = { version = \"1\", source = \"x\" }\n", "may not choose sources"),
            ("[library]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\nb = { version = \"1\", url = \"https://e.com\" }\n", "may not choose sources"),
            ("[library]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\na = \"1\"\n", "itself"),
            ("[library]\nname = \"a\"\n", "library.version"),
            ("[library]\nname = \"a\"\nversion = \"1.0.0\"\nhooks = \"x\"\n", "unknown key"),
        ] {
            let err = LibraryManifest::parse(text.as_bytes()).expect_err(text);
            assert!(err.contains(needle), "{text}: {err}");
        }
    }
}
