//! `Cargo.lock` dependency parsing, fixed-output crates.io fetch actions, and
//! offline vendor-tree assembly (`cargo-vendor` phase-separated state).

use std::path::{Path, PathBuf};

use anneal_action::{Action, ActionBuilder, Toolchain};
use anneal_core::Digest;

use crate::context::RuleContext;
use crate::rule::RuleError;

const CRATES_IO_SOURCE: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// One crates.io dependency pinned by `Cargo.lock`: its name, version, and the SHA-256
/// of its `.crate` tarball (the lockfile `checksum`, which is also the fixed-output pin).
pub(super) struct LockDep {
    pub(super) name: String,
    pub(super) version: String,
    pub(super) checksum: String,
}

impl LockDep {
    /// The `<name>-<version>` stem shared by the registry path, the `.crate` filename,
    /// and the extracted vendor directory.
    pub(super) fn base(&self) -> String {
        format!("{}-{}", self.name, self.version)
    }
}

/// The `cargo-vendor` phase-separated state shard: `(runtime, sorted crate pins)`.
pub(super) fn vendor_state_shard(runtime: &Toolchain, deps: &[LockDep]) -> Vec<String> {
    let mut shard = vec![runtime.identity().to_owned()];
    let mut pins: Vec<String> = deps
        .iter()
        .map(|d| format!("{}={}={}", d.name, d.version, d.checksum))
        .collect();
    pins.sort();
    shard.extend(pins);
    shard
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
        deps.push(LockDep {
            name: name.to_owned(),
            version: version.to_owned(),
            checksum: checksum.to_owned(),
        });
    }
    Ok((!deps.is_empty()).then_some(deps))
}

/// A fixed-output fetch (§FOD) for one crate, performed natively by the executor.
pub(super) fn fetch_action(dep: &LockDep) -> Result<Action, RuleError> {
    let expected = Digest::from_hex(&dep.checksum).map_err(|e| {
        RuleError::Message(format!(
            "{} {}: invalid checksum hex in Cargo.lock: {e}",
            dep.name, dep.version
        ))
    })?;
    let base = dep.base();
    let url = format!("https://static.crates.io/crates/{}/{base}.crate", dep.name);
    let output_path = PathBuf::from(format!(".anneal/fetch/{base}.crate"));
    Ok(Action::builder(
        format!("cargo_workspace fetch {base}"),
        Vec::<String>::new(),
    )
    .output("crate", output_path)
    .platform_independent()
    .fetch(url, expected)
    .try_build()?)
}

/// Add each fetched `.crate` as an input at `.anneal-crates/<base>.crate`.
pub(super) fn with_crates(mut builder: ActionBuilder, deps: &[LockDep]) -> ActionBuilder {
    for dep in deps {
        let base = dep.base();
        builder = builder.dependency_input(
            format!("crate:{base}"),
            format!(".anneal-crates/{base}.crate"),
            format!("cargo_workspace fetch {base}"),
            "crate",
        );
    }
    builder
}

/// The fetch-mode vendor-assembly prelude: extract each fetched `.crate` into `vendor/`
/// with `.cargo-checksum.json` and write `.cargo/config.toml` redirecting crates.io.
pub(super) fn assembly_prelude(deps: &[LockDep]) -> String {
    let mut s = String::from("mkdir -p vendor .cargo\n");
    for dep in deps {
        let base = dep.base();
        s.push_str(&format!("tar xzf .anneal-crates/{base}.crate -C vendor\n"));
        s.push_str(&format!(
            "printf '%s' '{{\"files\":{{}},\"package\":\"{}\"}}' > vendor/{base}/.cargo-checksum.json\n",
            dep.checksum
        ));
    }
    s.push_str(
        "cat > .cargo/config.toml <<'CARGOCFG'\n\
         [source.crates-io]\n\
         replace-with = \"vendored-sources\"\n\
         [source.vendored-sources]\n\
         directory = \"vendor\"\n\
         CARGOCFG\n",
    );
    s
}
