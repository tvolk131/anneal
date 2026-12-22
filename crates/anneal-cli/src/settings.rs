//! Resolve developer preferences once per invocation. No ambient environment
//! is consulted by Cargo rules and no local config file becomes a source.
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::{env, fs};

use anneal_core::{Configuration, ExecMode, OptLevel};
use anneal_rules::CargoTestOptions;
use clap::Args;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::ConfigArgs;

#[derive(Args)]
pub struct Flags {
    /// Minimum assurance for local action reuse and publication.
    #[arg(long, global = true, value_parser=["declared","validated","controlled","pinned"])]
    local_assurance: Option<String>,
    /// Additional minimum assurance for remote action reads and writes.
    #[arg(long, global = true, value_parser=["declared","validated","controlled","pinned"])]
    remote_assurance: Option<String>,
    /// Percentage of eligible hits to rebuild cold and compare (0 to 100).
    #[arg(long, global = true, value_parser=clap::value_parser!(u8).range(0..=100))]
    cache_sample_percent: Option<u8>,
    /// Extend quarantine to the same action over other input contents.
    #[arg(long, global = true)]
    quarantine_family: bool,
    /// Opt in to host-aware scheduling and local test reuse.
    #[arg(long, global = true, value_enum)]
    performance_profile: Option<Profile>,
    /// Use rustc incremental state for selected debug tests.
    #[arg(long, global = true, action = clap::ArgAction::Set)]
    incremental_tests: Option<bool>,
    /// Share read-only dependency artifacts across Linux incremental tests.
    #[arg(long, global = true, action = clap::ArgAction::Set)]
    shared_test_artifacts: Option<bool>,
    /// Reuse read-only dependency trees for macOS Cargo tests.
    #[arg(long, global = true, action = clap::ArgAction::Set)]
    reuse_vendor: Option<bool>,
    /// Allow private copies of matching Linux Cargo build targets in tests.
    #[arg(long, global = true, action = clap::ArgAction::Set)]
    seed_test_target: Option<bool>,
    /// Shorthand for --reuse-vendor and --seed-test-target.
    #[arg(long, global = true, action = clap::ArgAction::Set)]
    warm_tests: Option<bool>,
    /// Target size of the shared cache after automatic cleanup.
    #[arg(long, global = true, value_name = "SIZE")]
    auto_gc_max_bytes: Option<String>,
    /// Daily byte target for compiler checkpoints across this checkout.
    #[arg(long, global = true, value_name = "SIZE")]
    auto_gc_test_max_bytes: Option<String>,
    /// Expire cache entries older than this many days.
    #[arg(long, global = true, value_name = "DAYS")]
    auto_gc_max_age_days: Option<String>,
    /// Prune local warm working trees older than this many days.
    #[arg(long, global = true, value_name = "DAYS")]
    auto_gc_warm_max_age_days: Option<String>,
    /// Reclaim cache space when free disk falls below SIZE or N% (off by default).
    #[arg(long, global = true, value_name = "SIZE|PCT")]
    auto_gc_min_free: Option<String>,
}

impl Flags {
    /// Explicit global cache options must survive the scenario environment scrub.
    pub(crate) fn cache_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(value) = &self.local_assurance {
            args.push(format!("--local-assurance={value}"));
        }
        if let Some(value) = &self.remote_assurance {
            args.push(format!("--remote-assurance={value}"));
        }
        if let Some(value) = self.cache_sample_percent {
            args.push(format!("--cache-sample-percent={value}"));
        }
        if self.quarantine_family {
            args.push("--quarantine-family".into());
        }
        args
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Cargo {
    warm_tests: Option<bool>,
    incremental_tests: Option<bool>,
    reuse_vendor: Option<bool>,
    seed_test_target: Option<bool>,
    shared_test_artifacts: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Execution {
    machine_jobs: Option<NonZeroUsize>,
    jobs: Option<NonZeroUsize>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Cache {
    local_assurance: Option<String>,
    remote_assurance: Option<String>,
    sample_percent: Option<u8>,
    quarantine_family: Option<bool>,
    max_size: Option<String>,
    test_max_size: Option<String>,
    max_age: Option<String>,
    warm_max_age: Option<String>,
    min_free: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Policy {
    allow_incremental_tests: Option<bool>,
    allow_reuse_vendor: Option<bool>,
    allow_seed_test_target: Option<bool>,
}

#[derive(Clone, Copy, Deserialize, clap::ValueEnum, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Profile {
    Manual,
    Auto,
    /// Leave headroom for concurrent editor and worktree processes.
    Agents,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Performance {
    profile: Option<Profile>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Layer {
    performance: Performance,
    cargo: Cargo,
    execution: Execution,
    cache: Cache,
}

struct Setting<T> {
    value: Option<T>,
    source: String,
}

impl<T> Default for Setting<T> {
    fn default() -> Self {
        Self {
            value: None,
            source: String::new(),
        }
    }
}

impl<T> Setting<T> {
    fn apply(&mut self, value: Option<T>, source: &str) {
        if value.is_some() {
            self.value = value;
            self.source = source.into();
        }
    }
}

#[derive(Default)]
pub struct Resolved {
    local_assurance: Setting<String>,
    remote_assurance: Setting<String>,
    sample_percent: Setting<u8>,
    quarantine_family: Setting<bool>,
    profile: Setting<Profile>,
    incremental: Setting<bool>,
    vendor: Setting<bool>,
    seed: Setting<bool>,
    shared_artifacts: Setting<bool>,
    jobs: Setting<usize>,
    machine: Setting<NonZeroUsize>,
    bytes: Setting<String>,
    test_bytes: Setting<String>,
    age: Setting<String>,
    warm_age: Setting<String>,
    min_free: Setting<String>,
}

impl Resolved {
    fn merge(&mut self, layer: Layer, source: &str) {
        self.profile.apply(layer.performance.profile, source);
        let c = layer.cargo;
        self.incremental.apply(c.incremental_tests, source);
        self.vendor.apply(c.reuse_vendor.or(c.warm_tests), source);
        self.seed.apply(c.seed_test_target.or(c.warm_tests), source);
        self.shared_artifacts.apply(c.shared_test_artifacts, source);
        self.jobs
            .apply(layer.execution.jobs.map(NonZeroUsize::get), source);
        self.machine.apply(layer.execution.machine_jobs, source);
        self.local_assurance
            .apply(layer.cache.local_assurance, source);
        self.remote_assurance
            .apply(layer.cache.remote_assurance, source);
        self.sample_percent
            .apply(layer.cache.sample_percent, source);
        self.quarantine_family
            .apply(layer.cache.quarantine_family, source);
        self.bytes.apply(layer.cache.max_size, source);
        self.test_bytes.apply(layer.cache.test_max_size, source);
        self.age.apply(layer.cache.max_age, source);
        self.warm_age.apply(layer.cache.warm_max_age, source);
        self.min_free.apply(layer.cache.min_free, source);
    }

    fn tune(&mut self, host: crate::tuning::Host) {
        let advice = host.advise(self.profile.value == Some(Profile::Agents));
        let why = &advice.reason;
        if self.machine.value.is_none() {
            self.machine
                .apply(advice.machine.and_then(NonZeroUsize::new), why);
        }
        if self.jobs.value.is_none() {
            let limit = self
                .machine
                .value
                .map_or(advice.jobs, |n| advice.jobs.min(n.get()));
            self.jobs.apply(Some(limit), why);
        }
        if self.incremental.value.is_none() {
            self.incremental.apply(Some(advice.incremental), why);
        }
        if self.vendor.value.is_none() {
            self.vendor.apply(Some(advice.vendor), why);
        }
    }

    pub fn admission(&self) -> Result<anneal_exec::Admission, String> {
        use anneal_store::assurance::Minimum;
        let sample_percent = self.sample_percent.value.unwrap_or(0);
        if sample_percent > 100 {
            return Err("cache.sample_percent must be between 0 and 100".into());
        }
        Ok(anneal_exec::Admission {
            local: Minimum::parse(self.local_assurance.value.as_deref().unwrap_or("declared"))?,
            remote: Minimum::parse(self.remote_assurance.value.as_deref().unwrap_or("declared"))?,
            sample_percent,
            quarantine_family: self.quarantine_family.value.unwrap_or(false),
        })
    }

    pub fn cargo_tests(&self) -> CargoTestOptions {
        CargoTestOptions {
            incremental_tests: self.incremental.value,
            reuse_vendor: self.vendor.value,
            seed_test_target: self.seed.value,
            shared_test_artifacts: self.shared_artifacts.value.unwrap_or(false),
        }
    }

    pub fn machine_jobs(&self) -> Option<NonZeroUsize> {
        self.machine.value
    }
    pub fn jobs(&self) -> Option<usize> {
        self.jobs.value
    }

    pub fn maintenance(&self) -> Result<anneal_store::MaintenancePolicy, String> {
        crate::maintenance::parse_policy(|key| match key {
            "ANNEAL_AUTO_GC_TEST_MAX_BYTES" => Ok(self.test_bytes.value.clone()),
            "ANNEAL_AUTO_GC_MAX_BYTES" => Ok(self.bytes.value.clone()),
            "ANNEAL_AUTO_GC_MAX_AGE_DAYS" => Ok(days(&self.age)),
            "ANNEAL_AUTO_GC_WARM_MAX_AGE_DAYS" => Ok(days(&self.warm_age)),
            crate::maintenance::MIN_FREE => Ok(self.min_free.value.clone()),
            _ => unreachable!(),
        })
    }

    pub fn show(&self, explain: bool, json: bool) -> Result<i32, String> {
        self.maintenance()?;
        let mut rows = serde_json::Map::new();
        let mut add = |key: &str, v: Value, source: &str| {
            let source = if source.is_empty() { "default" } else { source };
            let mut entry = json!({"value":v});
            if explain {
                entry["source"] = json!(source);
            }
            if !json {
                let value = v
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string());
                print!("{key} = {value}");
                if explain {
                    print!("  ({source})");
                }
                println!();
            }
            rows.insert(key.to_string(), entry);
        };
        add(
            "performance.profile",
            json!(match self.profile.value {
                Some(Profile::Auto) => "auto",
                Some(Profile::Agents) => "agents",
                _ => "manual",
            }),
            &self.profile.source,
        );
        for (key, setting) in [
            ("cargo.incremental_tests", &self.incremental),
            ("cargo.reuse_vendor", &self.vendor),
            ("cargo.seed_test_target", &self.seed),
        ] {
            let source = if setting.value.is_none() {
                "BUILD fallback, otherwise off"
            } else {
                &setting.source
            };
            add(key, json!(setting.value.unwrap_or(false)), source);
        }
        add(
            "cargo.shared_test_artifacts",
            json!(self.shared_artifacts.value.unwrap_or(false)),
            &self.shared_artifacts.source,
        );
        let admission = self.admission()?;
        add(
            "cache.local_assurance",
            json!(admission.local.as_str()),
            &self.local_assurance.source,
        );
        add(
            "cache.remote_assurance",
            json!(admission.remote.as_str()),
            &self.remote_assurance.source,
        );
        add(
            "cache.sample_percent",
            json!(admission.sample_percent),
            &self.sample_percent.source,
        );
        add(
            "cache.quarantine_family",
            json!(admission.quarantine_family),
            &self.quarantine_family.source,
        );
        add("execution.jobs", json!(self.jobs.value), &self.jobs.source);
        add(
            "execution.machine_jobs",
            json!(self.machine.value),
            &self.machine.source,
        );
        add(
            "cache.max_size",
            json!(self.bytes.value),
            &self.bytes.source,
        );
        add(
            "cache.test_max_size",
            json!(self.test_bytes.value),
            &self.test_bytes.source,
        );
        add("cache.max_age", json!(self.age.value), &self.age.source);
        add(
            "cache.warm_max_age",
            json!(self.warm_age.value),
            &self.warm_age.source,
        );
        add(
            "cache.min_free",
            json!(self.min_free.value),
            &self.min_free.source,
        );
        if json {
            println!("{}", json!({"version":1,"ok":true,"settings":rows}));
        }
        Ok(0)
    }
}

fn days(s: &Setting<String>) -> Option<String> {
    s.value
        .as_ref()
        .map(|v| v.strip_suffix('d').unwrap_or(v).to_owned())
}

pub(crate) fn read(path: &Path) -> Result<toml::Table, String> {
    match fs::read_to_string(path) {
        Ok(text) => {
            toml::from_str(&text).map_err(|e| format!("{}: {}", path.display(), e.message()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

fn user_file() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".config"))
        })
        .map(|p| p.join("anneal/config.toml"))
}

pub fn paths(root: &Path, json: bool) -> Result<i32, String> {
    let mut files = vec![];
    for (scope, path) in [
        ("workspace", Some(root.join("anneal.toml"))),
        ("personal", user_file()),
        ("checkout", Some(root.join(".anneal/config.toml"))),
    ] {
        let exists = path.as_ref().is_some_and(|p| p.is_file());
        if !json {
            println!(
                "{scope:<10} {}  {}",
                path.as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "unconfigured".into()),
                if exists { "present" } else { "absent" }
            );
        }
        files.push(json!({"scope":scope,"path":path,"exists":exists}));
    }
    if json {
        println!("{}", json!({"version":1,"ok":true,"files":files}));
    } else {
        println!("Later files override earlier ones. Environment and CLI flags follow, subject to workspace policy. See anneal config show --explain.");
    }
    Ok(0)
}

fn variable(name: &str) -> Result<Option<String>, String> {
    env::var_os(name)
        .map(|v| v.into_string().map_err(|_| format!("{name} must be UTF-8")))
        .transpose()
}

fn boolean(name: &str) -> Result<Option<bool>, String> {
    variable(name)?
        .map(|v| match v.as_str() {
            "true" | "1" => Ok(true),
            "false" | "0" => Ok(false),
            _ => Err(format!("{name} must be true, false, 1 or 0")),
        })
        .transpose()
}

pub fn resolve(root: &Path, args: &ConfigArgs, config: &Configuration) -> Result<Resolved, String> {
    let mut out = Resolved::default();
    let project = root.join("anneal.toml");
    let mut table = read(&project)?;
    let policy: Policy = table
        .remove("policy")
        .map(toml::Value::try_into)
        .transpose()
        .map_err(|e| format!("{} [policy]: {e}", project.display()))?
        .unwrap_or_default();
    table.retain(|k, _| matches!(k, "cargo" | "execution" | "cache" | "performance"));
    let mut levels = vec![(project, table, false)];
    if let Some(path) = user_file() {
        levels.push((path.clone(), read(&path)?, true));
    }
    let local = root.join(".anneal/config.toml");
    levels.push((local.clone(), read(&local)?, false));
    for (path, table, user) in levels {
        // A checkout cannot opt its user's shared cache into deletion.
        if !user
            && table
                .get("cache")
                .and_then(toml::Value::as_table)
                .is_some_and(|cache| {
                    cache.keys().any(|k| {
                        !matches!(
                            k.as_str(),
                            "local_assurance"
                                | "remote_assurance"
                                | "sample_percent"
                                | "quarantine_family"
                        )
                    })
                })
        {
            return Err(format!(
                "{}: [cache] retention is only allowed in user settings",
                path.display()
            ));
        }
        let layer = toml::Value::Table(table)
            .try_into::<Layer>()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        out.merge(layer, &path.display().to_string());
    }
    let flags = &args.preferences;
    out.local_assurance
        .apply(flags.local_assurance.clone(), "--local-assurance");
    out.remote_assurance
        .apply(flags.remote_assurance.clone(), "--remote-assurance");
    out.sample_percent
        .apply(flags.cache_sample_percent, "--cache-sample-percent");
    out.quarantine_family.apply(
        flags.quarantine_family.then_some(true),
        "--quarantine-family",
    );
    out.admission()?;
    let warm = boolean("ANNEAL_WARM_TESTS")?;
    out.vendor.apply(warm, "ANNEAL_WARM_TESTS");
    out.seed.apply(warm, "ANNEAL_WARM_TESTS");
    for (setting, name) in [
        (&mut out.vendor, "ANNEAL_REUSE_VENDOR"),
        (&mut out.seed, "ANNEAL_SEED_TEST_TARGET"),
        (&mut out.incremental, "ANNEAL_INCREMENTAL_TESTS"),
        (&mut out.shared_artifacts, "ANNEAL_SHARED_TEST_ARTIFACTS"),
    ] {
        setting.apply(boolean(name)?, name);
    }
    for (setting, name) in [
        (&mut out.test_bytes, "ANNEAL_AUTO_GC_TEST_MAX_BYTES"),
        (&mut out.bytes, "ANNEAL_AUTO_GC_MAX_BYTES"),
        (&mut out.age, "ANNEAL_AUTO_GC_MAX_AGE_DAYS"),
        (&mut out.warm_age, "ANNEAL_AUTO_GC_WARM_MAX_AGE_DAYS"),
        (&mut out.min_free, crate::maintenance::MIN_FREE),
    ] {
        setting.apply(variable(name)?, name);
    }
    let count = |name| {
        variable(name)?
            .map(|v| {
                v.parse::<NonZeroUsize>()
                    .map_err(|_| format!("{name} must be a positive integer"))
            })
            .transpose()
    };
    if args.machine_jobs.is_none() {
        out.machine
            .apply(count("ANNEAL_MACHINE_JOBS")?, "ANNEAL_MACHINE_JOBS");
    }
    if args.jobs.is_none() {
        out.jobs
            .apply(count("ANNEAL_JOBS")?.map(NonZeroUsize::get), "ANNEAL_JOBS");
    }
    out.vendor.apply(flags.warm_tests, "--warm-tests");
    out.seed.apply(flags.warm_tests, "--warm-tests");
    out.vendor.apply(flags.reuse_vendor, "--reuse-vendor");
    out.seed.apply(flags.seed_test_target, "--seed-test-target");
    out.incremental
        .apply(flags.incremental_tests, "--incremental-tests");
    out.shared_artifacts
        .apply(flags.shared_test_artifacts, "--shared-test-artifacts");
    out.machine.apply(args.machine_jobs, "--machine-jobs");
    out.jobs.apply(args.jobs, "--jobs");
    out.test_bytes.apply(
        flags.auto_gc_test_max_bytes.clone(),
        "--auto-gc-test-max-bytes",
    );
    out.bytes
        .apply(flags.auto_gc_max_bytes.clone(), "--auto-gc-max-bytes");
    out.age
        .apply(flags.auto_gc_max_age_days.clone(), "--auto-gc-max-age-days");
    out.warm_age.apply(
        flags.auto_gc_warm_max_age_days.clone(),
        "--auto-gc-warm-max-age-days",
    );
    out.min_free
        .apply(flags.auto_gc_min_free.clone(), "--auto-gc-min-free");
    if let Some(name) = variable("ANNEAL_PERFORMANCE_PROFILE")? {
        let profile = <Profile as clap::ValueEnum>::from_str(&name, false)
            .map_err(|_| "ANNEAL_PERFORMANCE_PROFILE must be manual, auto or agents".to_owned())?;
        out.profile
            .apply(Some(profile), "ANNEAL_PERFORMANCE_PROFILE");
    }
    out.profile
        .apply(flags.performance_profile, "--performance-profile");
    if matches!(out.profile.value, Some(Profile::Auto | Profile::Agents)) {
        out.tune(crate::tuning::Host::detect(root));
    }
    for (setting, allowed) in [
        (&mut out.incremental, policy.allow_incremental_tests),
        (&mut out.vendor, policy.allow_reuse_vendor),
        (&mut out.seed, policy.allow_seed_test_target),
        (&mut out.shared_artifacts, policy.allow_incremental_tests),
    ] {
        if allowed == Some(false) {
            setting.apply(Some(false), "anneal.toml policy");
        }
        if config.axes().exec_mode == ExecMode::Hermetic {
            setting.apply(Some(false), "hermetic execution");
        }
    }
    if config.axes().opt_level != OptLevel::Debug {
        out.incremental.apply(Some(false), "release profile");
        out.shared_artifacts.apply(Some(false), "release profile");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_tests_forwards_shared_test_artifacts_default_off() {
        let mut resolved = Resolved::default();
        assert!(!resolved.cargo_tests().shared_test_artifacts);

        let layer: Layer = toml::from_str("[cargo]\nshared_test_artifacts = true\n").unwrap();
        resolved.merge(layer, "test");
        let opts = resolved.cargo_tests();
        assert!(opts.shared_test_artifacts);
        assert_eq!(opts.incremental_tests, None);
        assert_eq!(opts.reuse_vendor, None);
        assert_eq!(opts.seed_test_target, None);

        let warm_layer: Layer = toml::from_str("[cargo]\nwarm_tests = true\n").unwrap();
        let mut warm = Resolved::default();
        warm.merge(warm_layer, "test");
        assert!(!warm.cargo_tests().shared_test_artifacts);
    }

    #[test]
    fn outcome_disk_min_free_merges_from_user_layer() {
        let mut resolved = Resolved::default();
        let layer: Layer = toml::from_str("[cache]\nmin_free = \"12%\"\n").unwrap();
        resolved.merge(layer, "user");
        let policy = resolved.maintenance().unwrap();
        assert_eq!(
            policy.min_free,
            Some(anneal_store::FreeSpaceFloor::Percent(12))
        );
        let bad: Layer = toml::from_str("[cache]\nmin_free = \"90%\"\n").unwrap();
        resolved.merge(bad, "user");
        assert!(resolved
            .maintenance()
            .unwrap_err()
            .contains("ANNEAL_AUTO_GC_MIN_FREE"));
    }
}
