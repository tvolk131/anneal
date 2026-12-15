//! `Cargo.lock` dependency parsing, fixed-output crates.io fetch actions,
//! repo `.cargo/config.toml` preservation/merging, and offline vendor-tree
//! assembly from independent immutable package trees.

use std::path::{Path, PathBuf};

use anneal_action::{Action, Toolchain};
use anneal_core::{Digest, Label};

use crate::context::RuleContext;
use crate::rule::RuleError;

const CRATES_IO_SOURCE: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// One crates.io dependency pinned by `Cargo.lock`: its name, version, and the SHA-256
/// of its `.crate` tarball (the lockfile `checksum`, which is also the fixed-output pin).
pub(super) struct LockDep {
    pub(super) name: String,
    pub(super) version: String,
    pub(super) checksum: Digest,
}

impl LockDep {
    /// The `<name>-<version>` stem shared by the registry path, the `.crate` filename,
    /// and the extracted vendor directory.
    pub(super) fn base(&self) -> String {
        format!("{}-{}", self.name, self.version)
    }
}

/// Read any existing repository `.cargo/config.toml` (or legacy `.cargo/config`),
/// merge in the offline vendored-sources replacement for `crates-io`, and ingest
/// the resulting TOML into the CAS.
///
/// Preserves all other user settings (`[build]`, `[target.*]`, `[env]`, `[alias]`,
/// other `[source.*]` entries) instead of silently dropping `.cargo/config.toml`.
pub(super) fn merged_cargo_config_digest(ctx: &RuleContext) -> Result<Digest, RuleError> {
    let existing = if ctx.package_file_exists(Path::new(".cargo/config.toml")) {
        Some((
            ".cargo/config.toml",
            ctx.read_package_file(Path::new(".cargo/config.toml"))?,
        ))
    } else if ctx.package_file_exists(Path::new(".cargo/config")) {
        Some((
            ".cargo/config",
            ctx.read_package_file(Path::new(".cargo/config"))?,
        ))
    } else {
        None
    };

    let merged = merge_vendor_config(existing.as_ref().map(|(p, s)| (*p, s.as_str())))?;
    ctx.put_bytes(merged.as_bytes())
}

/// Pure TOML merge helper (unit-tested directly): merges `[source.crates-io]`
/// and `[source.vendored-sources]` onto an optional existing `.cargo/config.toml`.
fn merge_vendor_config(existing: Option<(&str, &str)>) -> Result<String, RuleError> {
    let mut root = match existing {
        Some((path, text)) => match text.parse::<toml::Value>() {
            Ok(toml::Value::Table(tbl)) => tbl,
            Ok(_) => {
                return Err(RuleError::Message(format!(
                    "cargo_workspace: {path} must be a TOML table"
                )));
            }
            Err(e) => {
                return Err(RuleError::Message(format!(
                    "cargo_workspace: parsing {path}: {e}"
                )));
            }
        },
        None => toml::map::Map::new(),
    };

    let source_val = root
        .entry("source".to_owned())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    let source_tbl = source_val.as_table_mut().ok_or_else(|| {
        RuleError::Message(
            "cargo_workspace: `.cargo/config.toml` `[source]` must be a TOML table".to_owned(),
        )
    })?;

    let mut crates_io = toml::map::Map::new();
    crates_io.insert(
        "replace-with".to_owned(),
        toml::Value::String("vendored-sources".to_owned()),
    );
    source_tbl.insert("crates-io".to_owned(), toml::Value::Table(crates_io));

    let mut vendored = toml::map::Map::new();
    vendored.insert(
        "directory".to_owned(),
        toml::Value::String("vendor".to_owned()),
    );
    source_tbl.insert("vendored-sources".to_owned(), toml::Value::Table(vendored));

    toml::to_string_pretty(&toml::Value::Table(root))
        .map_err(|e| RuleError::Message(format!("serializing merged .cargo/config.toml: {e}")))
}

/// Decide whether to fetch dependencies (§FOD), and which. `Some(deps)` only when there
/// is **no** committed `vendor/` **and** `Cargo.lock` lists crates.io dependencies.
pub(super) fn fetch_plan(ctx: &RuleContext) -> Result<Option<Vec<LockDep>>, RuleError> {
    if ctx.package_file_exists(Path::new("vendor"))
        || !ctx.package_file_exists(Path::new("Cargo.lock"))
    {
        return Ok(None);
    }
    let lock: toml::Value = ctx
        .read_package_file(Path::new("Cargo.lock"))?
        .parse()
        .map_err(|e| RuleError::Message(format!("parsing Cargo.lock: {e}")))?;
    let packages = match lock.get("package").and_then(|p| p.as_array()) {
        Some(p) => p,
        None => return Ok(None),
    };

    let mut deps = Vec::new();
    for pkg in packages {
        let source = match pkg.get("source").and_then(|s| s.as_str()) {
            Some(s) => s,
            None => continue,
        };
        let name = pkg.get("name").and_then(|n| n.as_str()).unwrap_or_default();
        let version = pkg
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if source != CRATES_IO_SOURCE {
            return Err(RuleError::Message(format!(
                "cargo_workspace fetch mode: unsupported dependency source {source:?} for \
                 {name} {version}; commit a vendor/ directory for this workspace instead"
            )));
        }
        let checksum = pkg
            .get("checksum")
            .and_then(|c| c.as_str())
            .ok_or_else(|| {
                RuleError::Message(format!(
                    "cargo_workspace fetch mode: {name} {version} has no inline checksum in \
                 Cargo.lock (regenerate with a current cargo, or vendor the workspace)"
                ))
            })?;
        // The archive stem is a single path component in both the unpack
        // sandbox and every consumer. Reject ambiguous package paths early.
        if name.is_empty()
            || version.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
            || !version
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-+_".contains(&c))
        {
            return Err(RuleError::Message(format!(
                "invalid registry package {name:?} {version:?} in Cargo.lock"
            )));
        }
        deps.push(LockDep {
            name: name.to_owned(),
            version: version.to_owned(),
            checksum: Digest::from_hex(checksum).map_err(|e| {
                RuleError::Message(format!(
                    "{name} {version}: invalid checksum hex in Cargo.lock: {e}"
                ))
            })?,
        });
    }
    Ok((!deps.is_empty()).then_some(deps))
}

/// Action name for a target-scoped crates.io fetch action.
///
/// Scoped by `label` so two `cargo_workspace` targets in the same build graph
/// never collide on action name in the scheduler; because `action.name` is
/// excluded from `action_digest`, both still hit the exact same FOD cache entry.
pub(super) fn fetch_action_name(label: &Label, dep: &LockDep) -> String {
    format!("cargo_workspace fetch {label} {}", dep.base())
}

/// A fixed-output fetch (§FOD) for one crate, performed natively by the executor.
pub(super) fn fetch_action(label: &Label, dep: &LockDep) -> Result<Action, RuleError> {
    let base = dep.base();
    let url = format!("https://static.crates.io/crates/{}/{base}.crate", dep.name);
    let output_path = PathBuf::from(format!(".anneal/fetch/{base}.crate"));
    Ok(
        Action::builder(fetch_action_name(label, dep), Vec::<String>::new())
            .output("crate", output_path)
            .platform_independent()
            .fetch(url, dep.checksum)
            .try_build()?,
    )
}

/// One sandbox per pin. Only this package's directory is captured, so a
/// failed extraction cannot publish a partial tree or touch another package.
/// The scheduler resolves the archive to its digest before cache lookup.
pub(super) fn unpack_action(
    label: &Label,
    dep: &LockDep,
    runtime: &Toolchain,
) -> Result<Action, RuleError> {
    let base = dep.base();
    let output = format!("vendor/{base}");
    let checksum = dep.checksum;
    // The materializer creates the output parent. Cargo checks the package
    // checksum against Cargo.lock, and Anneal tracks every file in the tree.
    let command = super::shell_cmd(&format!(
        "tar xzf archive.crate -C vendor\n\
         test -d '{output}' && test ! -L '{output}' || exit 1\n\
         test -f '{output}/Cargo.toml'\n\
         test ! -L '{output}/.cargo-checksum.json' && test ! -e '{output}/.cargo-checksum.json' || exit 1\n\
         printf '%s' '{{\"files\":{{}},\"package\":\"{checksum}\"}}' > '{output}/.cargo-checksum.json'\n"
    ));
    Ok(
        Action::builder(format!("cargo_workspace unpack {label} {base}"), command)
            .toolchain(runtime.clone())
            .dependency_input(
                "archive",
                "archive.crate",
                fetch_action_name(label, dep),
                "crate",
            )
            .output_tree("package", output)
            .local_extraction()
            .platform_independent()
            .try_build()?,
    )
}

#[cfg(test)]
mod tests {
    use super::merge_vendor_config;

    #[test]
    fn merge_vendor_config_without_existing_writes_vendored_sources() {
        let out = merge_vendor_config(None).unwrap();
        let parsed: toml::Value = out.parse().unwrap();
        assert_eq!(
            parsed["source"]["crates-io"]["replace-with"].as_str(),
            Some("vendored-sources")
        );
        assert_eq!(
            parsed["source"]["vendored-sources"]["directory"].as_str(),
            Some("vendor")
        );
    }

    #[test]
    fn merge_vendor_config_preserves_repo_settings_and_replaces_crates_io() {
        let existing = r#"
[build]
rustflags = ["--cfg", "my_repo_flag"]

[env]
MY_CUSTOM_ENV = "hello"

[source.crates-io]
replace-with = "some-mirror"

[source.my-other-registry]
registry = "sparse+https://example.invalid/"
"#;
        let out = merge_vendor_config(Some((".cargo/config.toml", existing))).unwrap();
        let parsed: toml::Value = out.parse().unwrap();
        assert_eq!(parsed["env"]["MY_CUSTOM_ENV"].as_str(), Some("hello"));
        assert_eq!(
            parsed["build"]["rustflags"][1].as_str(),
            Some("my_repo_flag")
        );
        assert_eq!(
            parsed["source"]["my-other-registry"]["registry"].as_str(),
            Some("sparse+https://example.invalid/")
        );
        assert_eq!(
            parsed["source"]["crates-io"]["replace-with"].as_str(),
            Some("vendored-sources")
        );
        assert_eq!(
            parsed["source"]["vendored-sources"]["directory"].as_str(),
            Some("vendor")
        );
    }
}
