//! Safe, low-cost cooperative environment normalization for Anneal actions.
//!
//! Activated by `--execution-policy normalized` (and also layered beneath
//! `--execution-policy hermit`). This module provides a small, auditable set of
//! deterministic environment defaults that eliminate common ambient host
//! variance (tool timestamps, timezone, locale/collation, Darwin/LLVM static
//! archive dates) without degrading security or changing program semantics.
//!
//! ## Scope and honest boundaries
//!
//! - **Cooperative only**: setting `SOURCE_DATE_EPOCH` and `TZ=UTC` normalizes
//!   tools that honor those variables; it does **not** virtualize raw clock
//!   syscalls (`clock_gettime`, `gettimeofday`) or filesystem metadata
//!   (`stat` mtimes, inode numbers, `readdir` order).
//! - **No unsafe global predictable randomness**: this module deliberately does
//!   **not** set `PYTHONHASHSEED=0`, `PERL_HASH_SEED=0`, or similar global
//!   hash-seed overrides. Individual rules that require a fixed seed for an
//!   isolated build step declare it explicitly in their keyed action env, which
//!   [`environment`] preserves verbatim.
//! - **No deprecated noisy variables**: this module deliberately does **not**
//!   set `GZIP=-n`, because GNU `gzip` prints a deprecation warning to stderr
//!   whenever `GZIP` is set in the environment.
//! - **Explicit overrides win**: every entry in `declared` overwrites any
//!   default with the same key so keyed user/rule declarations are never
//!   silently clobbered.
//!
//! See `docs/normalization.md` for the full contract.

use std::collections::BTreeMap;

/// Stable version tag folded into action cache keys when environment
/// normalization is active.
///
/// Bump this constant whenever [`DEFAULTS`] changes so normalized cache entries
/// never alias across different default environments.
pub const VERSION: &str = "anneal-normalize-v1";

/// Stable default `SOURCE_DATE_EPOCH`: `2000-01-01T00:00:00Z`.
///
/// Chosen over Unix epoch `0` (`1970-01-01`) because ZIP/DOS timestamps require
/// dates on or after `1980-01-01` (`315532800`), and some tools treat `0` as
/// unset. `946684800` is unambiguously non-zero, Y2K-clean, and accepted by
/// tar, gzip, ZIP/wheels, JARs, compilers, and documentation generators.
pub const SOURCE_DATE_EPOCH: &str = "946684800";

/// Default timezone (`UTC`) for normalized execution.
pub const TZ: &str = "UTC";

/// Default deterministic UTF-8 locale (`C.UTF-8`) matching Anneal's sandbox
/// environment contract (`docs/sandbox-contract.md`).
pub const LOCALE: &str = "C.UTF-8";

/// The complete ordered table of normalized environment defaults.
///
/// Any change to this table **must** bump [`VERSION`].
pub const DEFAULTS: &[(&str, &str)] = &[
    ("LANG", LOCALE),
    ("LC_ALL", LOCALE),
    ("SOURCE_DATE_EPOCH", SOURCE_DATE_EPOCH),
    ("TZ", TZ),
    ("ZERO_AR_DATE", "1"),
];

/// Build the effective action environment for normalized execution by merging
/// [`DEFAULTS`] with `declared` action environment variables.
///
/// Explicit declarations in `declared` always take precedence over defaults so
/// keyed rule and user overrides (for example, a rule's explicit
/// `SOURCE_DATE_EPOCH` or `LC_ALL`) are preserved verbatim.
pub fn environment(declared: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::new();
    for &(key, value) in DEFAULTS {
        merged.insert(key.to_owned(), value.to_owned());
    }
    for (key, value) in declared {
        merged.insert(key.clone(), value.clone());
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_declared_env_returns_exact_documented_defaults() {
        let env = environment(&BTreeMap::new());
        let expected: BTreeMap<String, String> = BTreeMap::from([
            ("LANG".to_owned(), "C.UTF-8".to_owned()),
            ("LC_ALL".to_owned(), "C.UTF-8".to_owned()),
            ("SOURCE_DATE_EPOCH".to_owned(), "946684800".to_owned()),
            ("TZ".to_owned(), "UTC".to_owned()),
            ("ZERO_AR_DATE".to_owned(), "1".to_owned()),
        ]);
        assert_eq!(env, expected);
    }

    #[test]
    fn explicit_declared_overrides_take_precedence_and_extra_keys_are_preserved() {
        let declared = BTreeMap::from([
            ("SOURCE_DATE_EPOCH".to_owned(), "315532800".to_owned()),
            ("TZ".to_owned(), "Etc/GMT".to_owned()),
            ("LC_ALL".to_owned(), "C".to_owned()),
            ("ZERO_AR_DATE".to_owned(), "0".to_owned()),
            ("PATH".to_owned(), "/nix/store/fake/bin".to_owned()),
            ("CUSTOM_FLAG".to_owned(), "enabled".to_owned()),
        ]);

        let env = environment(&declared);
        assert_eq!(env["SOURCE_DATE_EPOCH"], "315532800");
        assert_eq!(env["TZ"], "Etc/GMT");
        assert_eq!(env["LC_ALL"], "C");
        assert_eq!(env["LANG"], "C.UTF-8");
        assert_eq!(env["ZERO_AR_DATE"], "0");
        assert_eq!(env["PATH"], "/nix/store/fake/bin");
        assert_eq!(env["CUSTOM_FLAG"], "enabled");
    }

    #[test]
    fn does_not_inject_unsafe_global_randomness_or_noisy_tool_vars() {
        let env = environment(&BTreeMap::new());
        for forbidden in [
            "PYTHONHASHSEED",
            "PERL_HASH_SEED",
            "PERL_PERTURB_KEYS",
            "GZIP",
            "PYTHONDONTWRITEBYTECODE",
            "NO_COLOR",
        ] {
            assert!(
                !env.contains_key(forbidden),
                "normalize::environment must not globally inject {forbidden}"
            );
        }
    }

    #[test]
    fn defaults_table_is_sorted_unique_and_matches_versioned_contract() {
        assert!(!VERSION.is_empty());
        assert_eq!(VERSION, "anneal-normalize-v1");
        assert_eq!(
            SOURCE_DATE_EPOCH.parse::<u64>().unwrap(),
            946_684_800,
            "SOURCE_DATE_EPOCH must parse as 2000-01-01T00:00:00Z"
        );
        for pair in DEFAULTS.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "DEFAULTS must stay strictly sorted by key: {:?} vs {:?}",
                pair[0].0,
                pair[1].0
            );
        }
    }

    #[test]
    fn merge_is_idempotent() {
        let declared = BTreeMap::from([
            ("CUSTOM".to_owned(), "1".to_owned()),
            ("SOURCE_DATE_EPOCH".to_owned(), "1700000000".to_owned()),
        ]);
        let once = environment(&declared);
        let twice = environment(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn explicit_empty_string_override_is_preserved() {
        let declared = BTreeMap::from([
            ("TZ".to_owned(), String::new()),
            ("SOURCE_DATE_EPOCH".to_owned(), String::new()),
        ]);
        let env = environment(&declared);
        assert_eq!(env["TZ"], "");
        assert_eq!(env["SOURCE_DATE_EPOCH"], "");
        assert_eq!(env["LANG"], "C.UTF-8");
        assert_eq!(env["LC_ALL"], "C.UTF-8");
        assert_eq!(env["ZERO_AR_DATE"], "1");
    }
}
